# Running it on a weaker PC

What this build is for: a PC that runs out of card memory, RAM, disk or processor on the title's own
settings. We have numbers from **two** PCs only (RTX 3070 Ti and RTX 3060 Ti, both 8 GB, both with
32 GB of RAM). Anything below them is marked **not tested**: it follows from what each
setting does, not from a measurement.

## Before the first start

1. The newest NVIDIA driver, and the
   [Visual C++ runtime](https://aka.ms/vs/17/release/vc_redist.x64.exe).
2. Windows' page file on "automatically managed". The program asks for 17 to 19 GB and kept 13 to
   17 GB of it in RAM in our runs. **16 GB of RAM: not tested**, expect paging; close everything else.
3. Say yes when it offers the DLSS files. Without them the scene is rendered at 1280x720 instead of
   960x540, 1.8 times the pixels.
4. **The first start is slow, then preload.** Every new place stands still while its shaders are made, and the
   title ends itself when a load stands still for about half a minute (start it again: what was made is kept).
   Once you were in the world, `PRELOAD SHADERS` in F1 ([how](caches.md)) makes those ahead.
5. The package on an SSD if you can. If not: `GAME ON SSD: CACHE` ([how](caches.md)).

## What helps what

| What is short | Set (F1) | Why |
| --- | --- | --- |
| Card, too slow | `NEAR: OBJECTS UP TO` 60 m, `NEAR: DISTANCE` 0.1 | fewer objects, and the same objects again in each shadow. About two thirds of the card's time outside was drawing objects. 60 m is **not tested** |
| Card, still too slow | `NEAR: WATER UP TO` `NONE`, scene size 360 | no sea; 360 is **not tested** and soft |
| Card memory | keep 540 or lower, `NEAR: DROP BEHIND` on, `NEAR: ROADS AND BUILDINGS` 0.5 | less full detail at once. 8 GB was nearly full even so. 6 GB: **not tested** |
| RAM | as card memory, and close other programs | what is not loaded takes no room |
| Hard disk | `GAME ON SSD: CACHE` 16 or 32, `NEAR: FAST DRIVING ORDER` and `LOOK AHEAD` on | waits went from seconds to milliseconds for places seen before |
| Processor | `NEAR: OBJECTS UP TO` and `NEAR: DISTANCE` lower | fewer draws to prepare: 46 ms a frame with the title's distances, 35 to 37 with these |
| The whole PC lags | `START.cmd --set VICTORY_PROCESS_PRIORITY=normal --set VICTORY_PIPELINE_WORKERS=4` | the program is otherwise ahead of your other programs and makes shaders on 12 threads (suspected from one report, **not tested**). Processors with fewer than 12 threads: try it first |

## What to expect

On our 8 GB cards: about **15 fps** in the world on the faster one with these settings, 17 to 18 without the sea
(`NEAR: WATER UP TO` `NONE`), against 13 with the title's own. Not 30. And the picture is emptier: things pop in, the horizon is bare.
[All numbers](../README.md#what-we-measured).

If you want more picture instead, raise `NEAR: OBJECTS UP TO` first; it is the setting you see most.
