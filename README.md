# Project Scars of Time

**Play *Chrono Trigger* (Nintendo DS) as a native Windows program, rebuilt from its ROM on
your own PC.**

Project Scars of Time is a **builder**, not a game. You provide your own legally
obtained ROM (`.nds`); it translates the game's machine code into Rust, compiles that into a
normal Windows `.exe`, and leaves the result beside your ROM. The repository holds no game
files (code, pictures, music or text): the game only exists on the PC of whoever supplies it.
The screenshots below show a game built this way, running.

This is the same approach as the well-known *Super Mario 64* decompilation and recompilation
projects: the tools are public, the game is not, and everyone builds from their own copy.

## Screenshots

The recompiled game running natively (both DS screens, shown at 2x):

| | | |
|:-:|:-:|:-:|
| <img src="docs/screenshots/game-house.png" width="256" alt="In Crono's house, with the touch-screen menu and map below"> | <img src="docs/screenshots/game-talk.png" width="256" alt="A conversation in Crono's house"> | <img src="docs/screenshots/game-world-map.png" width="256" alt="The opening flight over the world map"> |
| Playing, with the DS touch-screen menu | Story scenes and text | The opening over the world map |
| <img src="docs/screenshots/game-name-entry.png" width="256" alt="Naming a character with the touch-screen keyboard"> | <img src="docs/screenshots/game-settings.png" width="256" alt="The game's own settings screen"> | |
| Touch-screen name entry | The game's own settings | |

The game's window and its menu bar. Every setting is a menu choice (presets first, with
optional sliders), and none of them change the game itself:

| | |
|:-:|:-:|
| <img src="docs/screenshots/window-game.png" width="300" alt="The game window with its menu bar: Game, View, Sound, Controls, Tweaks, Advanced, Help"> | <img src="docs/screenshots/menu-view-size.png" width="320" alt="View menu: window size 1x to 8x, fullscreen, sharp or smooth scaling"> |
| The game window and its menu bar | View: window size up to 8x or "fits the screen", fullscreen, sharp or smooth scaling |
| <img src="docs/screenshots/menu-tweaks-screens.png" width="320" alt="Tweaks, Screens: stacked, side by side, picture-in-picture, detached"> | <img src="docs/screenshots/menu-tweaks-colours.png" width="320" alt="Tweaks, Colours: as stored, original DS screen, DS Lite, DSi, 3DS"> |
| Screens: stacked, side by side, picture-in-picture or detached | Colours: as stored, or like an original DS, DS Lite, DSi or 3DS screen |
| <img src="docs/screenshots/menu-sound.png" width="320" alt="Sound menu: volume, mute, sound buffer presets"> | <img src="docs/screenshots/menu-advanced.png" width="320" alt="Advanced menu: game priority, sound processor, sliders, save backups, reports"> |
| Sound: volume, mute, and buffer presets for slower PCs | Advanced: priority, recompiled or interpreted sound processor, backups, reports |
| <img src="docs/screenshots/menu-game.png" width="320" alt="Game menu: pause, pause when inactive, back up save now, open saves folder, exit"> | |
| Game: pause, back up your save, open the saves folder | |

The builder, and the settings windows of a built game:

| | |
|:-:|:-:|
| <img src="docs/screenshots/window-builder.png" width="420" alt="The builder window: choose your ROM, check what's needed, build"> | <img src="docs/screenshots/window-controls.png" width="420" alt="Controls window: keys, controller buttons and touch points"> |
| The builder: choose your ROM, check what's needed, press Build | Controls: keyboard, controller and touch-screen spots |
| <img src="docs/screenshots/window-sliders.png" width="320" alt="Sliders window: volume, sound buffer, screen sizes"> | <img src="docs/screenshots/window-about.png" width="380" alt="About window: what the program is and who made it"> |
| Optional sliders between the presets | About: what it is and who made it |

## Which game

- **Made for and tested with:** *Chrono Trigger* for Nintendo DS, **USA release**
  (English/French).
- **Other DS games:** the recompiler itself is general (it reads any DS ROM's layout), but
  only *Chrono Trigger* DS has been played and checked from start to finish. Other games may
  stop on hardware features they use that this game doesn't. Treat them as experiments.
- **Other releases** of *Chrono Trigger* DS (Japan, Europe) haven't been tested.

## What you get

- The game running **natively** on Windows: no emulator window, no BIOS files, no plugins.
- **Preserved edition:** the game exactly as it plays on a DS. Settings change only how it's
  shown, heard and controlled, never the game itself, and frames are never skipped.
- Both DS screens side by side, stacked, or one large with the other picture-in-picture;
  window sizes up to "largest that fits"; sharp or smooth scaling.
- Keyboard and mouse (the mouse is the touch screen), plus controllers: Xbox, PlayStation 4/5,
  Switch Pro and others, with a "teach this controller" option for anything unusual.
- Your saves stay in a normal save file you can back up; there's a saves manager.
- Light on old PCs: the default settings are the lightest ones, and heavier options (such as
  the Direct3D 11 renderer) are opt-in.
- If something goes wrong, a crash/bug report folder with a replay that reproduces the
  session exactly.

## How it works

A DS has two ARM processors: an **ARM9** that runs the game and an **ARM7** that runs sound,
touch and other devices. Normally an emulator reads their instructions one at a time while
the game runs. Project Scars of Time does that work ahead of time (**static recompilation**):

1. **Checking your ROM:** reads the ROM's layout (main program, its overlays and
   compressed sections) and confirms it's a DS ROM.
2. **Playing the intro to record code:** runs the opening once, unseen, to find code that
   only appears in memory while the game runs (including the ARM7's).
3. **Studying the code:** finds every function and branch target (about 670,000
   instructions).
4. **Writing it out as Rust:** turns each instruction into equivalent Rust, split into
   crates of a few MB each.
5. **Compiling for this PC:** builds those crates with your own Rust compiler, optimised.
6. **Finishing and backing up:** checks the result and makes the `.exe`.

The built program pairs that translated code with a runtime that stands in for the rest of
the DS hardware: 2D graphics, sound, timers, DMA, the cartridge and the second processor.
Anything the recompiler couldn't see ahead of time falls back to an interpreter that shares
the same instruction code. Time is counted deterministically, so a recompiled run and an
interpreted run of the same input end in **byte-identical** states: that is the main test.
The game's pictures, music and text are read from your ROM each time it starts.

More detail: [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## Building your game

You need Windows 10 (1607) or later, a sound device, and about 25 minutes the first time.

1. Install [Rust](https://rustup.rs/) and the
   [C++ build tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/)
   ("Desktop development with C++").
2. Provide your own legally obtained *Chrono Trigger* DS ROM (`.nds`).
3. Build the builder: `cargo build --release`
4. Run `target\release\nds-recomp.exe` (double-click). Choose your ROM, check that everything
   needed is ticked, and press **Build**. Progress bars show each step; a full build takes
   about 25 minutes on a recent 4-core PC (there's an option to leave half the CPU free).
5. Double-click the finished `.exe` beside your ROM.

**Minimum PC to play:** about a 2012 dual-core processor. See
[docs/PLAYING.md](docs/PLAYING.md) for controls, saves and settings.

## The rules it keeps

- **Provide your own legally obtained copy of the game** (its ROM, `.nds`). The builder
  contains no game code, graphics, music or text, and no game files will be shared here (the
  screenshots only show what a build looks like). Requests for
  ROMs or built games will be closed.
- **Built games stay with you.** A built program contains translated game code: never share
  it. Share this builder instead.
- **Offline and private:** building downloads nothing unless you allow it (for missing Rust
  crates), and nothing leaves your PC.

## Legal

Project Scars of Time is an independent, non-commercial project. It is not affiliated with,
endorsed by or sponsored by Nintendo or Square Enix. *Chrono Trigger* is a trademark of
Square Enix; Nintendo DS is a trademark of Nintendo. The game names here only say which game
the builder works with. Apart from a few screenshots of the game running, shown here to
illustrate the project, this repository contains no copyrighted game material.

Made by ANP (A. Poulos), with Claude (Anthropic): an AI-assisted recompilation project.

## Licence

The builder's code: MIT or Apache-2.0, at your option (`LICENSE-MIT`, `LICENSE-APACHE`).
