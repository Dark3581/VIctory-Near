# VIctory Near

**[Download the latest release](https://github.com/Dark3581/VIctory-Near/releases/latest/download/VIctory-Near-Public.zip)** (Windows, a test build) ·
[all releases](https://github.com/Dark3581/VIctory-Near/releases)

A build of **[VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)** that can
make the title **draw and load less**: only what is near you, in full detail, and let go of
the rest. It is for a PC that does not keep up with the whole scene: 8 GB of card memory,
32 GB of RAM, a package on a hard disk.

Everything it changes is a setting in the **F1 menu** (the `NEAR:` lines and
`GAME ON SSD: CACHE`). With the `NEAR:` lines at the title's own values its code runs unchanged;
a few other defaults differ from VIctory-NVIDIA's, see
[Getting the same result](docs/testing.md#getting-the-same-result).

No title files are in here. You need your own copy.

**Nearly all of this is other people's work.** It stands on VIctory-NVIDIA, which stands on
[foxhound](https://github.com/readmet3xt-lab/foxhound) and
[VIctory](https://github.com/Marvisak/VIctory); see [Credits](#credits). What VIctory-NVIDIA
itself brings is in [its own README](docs/README-victory-nvidia.md).


**Pages:** [how it differs, and why](docs/how-it-differs.md) · [weaker PCs](docs/low-spec.md) · [preload and the caches](docs/caches.md) ·
[how to test](docs/testing.md) · [every run we measured](docs/measurements.md) · [contributing](CONTRIBUTING.md) · [authors](AUTHORS.md)

## Start

1. Take the zip from [Releases](../../releases) (or [build it](CONTRIBUTING.md#build)) and unpack it anywhere but the
   title's own folder.
2. `START.cmd`. It asks once for the folder with `game_scarlett_master.exe`, and once whether to fetch NVIDIA's
   DLSS files (say yes).
3. The first minutes are a slide show while shaders are made. **Get into the world once, then F1,
   `PRELOAD SHADERS`**, before you judge the speed ([why, and what is kept](docs/caches.md)).
4. F1 is the settings (kept at once), F3 the frame rate. Do not minimise the window: that ends the title.

Needs: Windows 10 or 11, an NVIDIA card (8 GB tried), 32 GB of RAM (tried), the one version of the title named below.

## Why it differs from VIctory-NVIDIA

VIctory-NVIDIA makes the title run as it is, and run faster. This build also changes **how much the title asks for**,
for PCs where running it as it is does not fit.

| | VIctory-NVIDIA | here |
| --- | --- | --- |
| What is drawn | what the title draws | what is near, with ten settings in F1 for how near |
| Behind you | as the title | full detail let go of |
| Driving fast | as the title | roads and ground first, measured a second ahead |
| The sea | all of it | in squares round you, or none |
| Shadows | 12 lamps, the title's sun distance | 4 lamps, sun to 100 m |
| Package on a hard disk | read from it | can be kept on the SSD as it is read (`GAME ON SSD: CACHE`) |
| Our work under it | | reads in one sweep of the disk with the textures drawn now first, textures nobody looked at for 10 s let go, less RAM and processor time for the copies |
| For | everybody | cards and PCs that do not keep up, at the cost of the far picture |

The whole list, what each change is for, what we tried and took out, and the defaults that differ:
[docs/how-it-differs.md](docs/how-it-differs.md).

If your PC runs VIctory-NVIDIA well, use that: it is the better picture.

## What it does

| F1 line | Tested value | What it does |
| --- | --- | --- |
| NEAR: DISTANCE | 0.3 | the title's own distance scale (1.0 by itself, 0.1 is the least its settings take) |
| NEAR: ROADS AND BUILDINGS | 0.6 | how far full detail reaches for the things that have far versions |
| NEAR: FAR VERSIONS | off | the simple far versions are all but gone: empty instead of odd shapes |
| NEAR: OBJECTS UP TO | 100 m | the culling leaves out every object whose middle is further away |
| NEAR: WATER UP TO | 200 m | the sea is cut off in squares round you (`NONE`: no water) |
| NEAR: DROP BEHIND | on | full detail behind you or out of sight is not asked for |
| NEAR: FAST DRIVING ORDER | on | above 15 m/s: far versions, then roads and ground, small things last |
| NEAR: LOOK AHEAD | on | streaming is measured from one second ahead of you |
| NEAR: LAMP SHADOWS | 4 | lamps that cast a shadow at once (12 by itself) |
| NEAR: SUN SHADOW UP TO | 100 m | the sun's shadow ends there |
| GAME ON SSD: CACHE (GB) | off | for a package on a hard disk: what is read is kept on the drive Windows is on |

How it is done: the title's own code is changed in memory before it starts. Nothing on disk
is touched. The changes are made for **one version** of the title (BLAKE3
`b99f876b...39e93`, an executable of 120,181,760 bytes). Every byte that is replaced and
every constant a change points at is checked first; with any other version the line
`near settings  left out` is printed and the title runs unchanged. All of it is in
[`near.rs`](crates/victory-game/src/near.rs).

## How far it loads

With the tested values:

- objects: **100 m** from the camera (their middle; a big piece of ground is drawn whole)
- sea: the squares that reach within **200 m** of you on the ground axes
- sun shadow: **100 m**; lamps with a shadow: **4**
- roads and buildings: full detail to **60%** of their distance, small things to **30%**
- behind you: full detail is not loaded; it comes back as you turn round
- the streamed area itself is still the title's own (at least 1000 m); what is asked for in
  it is what got smaller

What it costs in the picture: things pop in as you come near, distant buildings and the far
coast are missing, and the horizon is empty.

## What we measured

One PC: RTX 3070 Ti 8 GB, Core i5-11600K, 32 GB RAM, Windows 10, package on a 7200 rpm hard
disk, the console profile that needs the least. The scene is rendered at 960x540 and upscaled
by DLSS to 1920x1080. The routes differed from run to run, so compare the rows only roughly;
the numbers are from the program's own log, for the seconds with more than about 500 draws
(the world, not the menus). These runs were made with the diagnostics build and a script that
made the same code changes; the F1 settings make the same bytes (a test compares them), but
**this release build with its F1 lines has not been played yet**.

| Run | Typical fps (10% / 90%) | Draws a frame | CPU work a frame | Seconds with a frame over 0.2 s |
| --- | --- | --- | --- | --- |
| title's own distances | 13.0 (10.1 / 17.8) | 6,172 | 46 ms | 24 of 381 |
| DISTANCE 0.3 alone | 14.3 (12.0 / 17.6) | 4,676 | 45 ms | 11 of 212 |
| 0.1 alone | 16.7 (14.7 / 18.8) | 4,405 | 39 ms | 7 of 256 |
| + far versions off | 17.8 (13.2 / 19.9) | 2,730 | 39 ms | 7 of 198 |
| + objects to 100 m | 17.2 (14.0 / 20.6) | 2,953 | 37 ms | 4 of 181 |
| roads 0.6, objects 100 m, drop behind, fast order, look ahead, shadows (no water) | 18.0 (12.8 / 25.8) | 1,985 | 35 ms | 28 of 1,060 |
| the same, with water to 200 m (**this release's settings**) | 14.9 (12.7 / 17.6) | 3,067 | 47 ms | not counted |

**These are not all the runs.** The others, slower ones at similar settings among them (13.5 to 14.7), are in
[every run we measured](docs/measurements.md), with the data the table is made from.

Two more measurements:

- **Disk.** Before the SSD cache, an item waited about **1 to 10 seconds** on the hard disk
  for much of a drive, almost all of it for the disk to start. With the cache filled, the
  typical wait was **0.003 to 0.05 seconds** (at 8,000 to 10,000 requests in 5 seconds),
  and more than 98% of the reads came from the SSD. Places not seen before still come from
  the hard disk the first time.
- **The card**, with a timer on (so slower than normal): about 52 ms a frame outside, of
  which about two thirds are drawing objects (the main picture, the same objects again for
  lamp shadows, and for the sun's shadow), and about 14 ms compute effects. That is why
  fewer objects help, and why 30 fps is not reached with these settings alone.

A second PC (RTX 3060 Ti 8 GB, 32 GB RAM, DLSS off, so 1280x720), first evening, shaders not
made yet: **8 to 11 fps** in the world. Its first load (without these settings) ended after 32
seconds without a frame: the title stops itself when a load stalls that long, here while more
than 2,000 shader programs were being made. The next load, with the settings, stalled for 8
seconds and went on. The whole PC lagged while it played (see the known problems below).

The first start of the F1 version on the PC of the table made its shaders anew: **0.1 to 0.7 fps
in the world for the first minute, then 3 to 17 for four more**, 14 to 17 in the good stretches,
with about 440 shader programs still to make when it was closed. The speed once all are made has
not been measured with this build yet.

What we did **not** check: other cards, AMD or Intel, ray tracing, Series X profile, other
versions of the title, long sessions. The water setting was seen to draw the sea; whether it
stops at 200 m has not been confirmed from a screenshot yet.

Known problems: roads that are missing for a moment at high speed, an odd fence in the road
now and then, graphics memory still nearly full on 8 GB, pop-in. The program runs above normal
priority and makes shaders on most of the processor, so a new place can make the whole PC lag; a start
that does neither is in [docs/testing.md](docs/testing.md). A camera cut-off setting
was tried and removed: it froze the title twice.

## Build

`cargo build --release --locked -p victory`; more in [CONTRIBUTING.md](CONTRIBUTING.md).

## Credits

- **[VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)** by trustno1-coder and
  its contributors: the base of all of this, at commit `e1f2eb60`, with our own work on the hard disk, the
  card's memory and the CPU on top (`4e498d6b`).
- **[foxhound](https://github.com/readmet3xt-lab/foxhound)** by readmet3xt-lab, and through it
  **[VIctory](https://github.com/Marvisak/VIctory)** by Marvisak and its contributors, and the
  others both READMEs name ([fxceless](https://github.com/fxceless/victory-fork),
  [avatarmanz](https://github.com/avatarmanz/VIctory-7900XTX),
  [Belobug](https://github.com/Belobug/VIctory-Belobug-AMD),
  [DexNom](https://github.com/DexNom/VIctory),
  [codec-d](https://github.com/codec-d/cool_fox)).
- NVIDIA Streamline, DLSS and Reflex are NVIDIA's and loaded from files you get from NVIDIA.
- The Direct3D 12 Agility SDK file is Microsoft's.

Added here: the near settings ([`near.rs`](crates/victory-game/src/near.rs) and the F1 lines),
`victory cache-fill`, the option that skips the water's surface.

Not affiliated with the maker of the title, NVIDIA, Microsoft or any of the projects above.

## Licence

GPL-3.0-or-later, as VIctory, foxhound and VIctory-NVIDIA: see [LICENSE](LICENSE). The source of every release is this
repository at the release's tag.
