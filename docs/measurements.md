# Every run we measured

One PC: RTX 3070 Ti 8 GB, Core i5-11600K, 32 GB RAM, Windows 10, package on a 7200 rpm disk. Series S profile, 960x540
upscaled by DLSS to 1920x1080, frame generation off, ray tracing off. Rendered frames, not generated ones.

These are the program's own `fps,` lines (one about every 5 seconds), taken out of its logs with nothing else from them:
[fps-lines.txt](measurements/fps-lines.txt). [summary.py](measurements/summary.py) makes the table below from it.
World lines only (more than 500 draws a frame). The routes were not the same, so differences of one or two fps between
runs mean nothing.

| Run | Settings | Lines | fps | 10% | 90% | Draws | CPU ms | Ended |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 01-title | the title's own distances | 77 | 13.0 | 10.1 | 17.8 | 6,172 | 46 | closed by hand |
| 02-d0.3 | distance 0.3 | 44 | 14.3 | 12.0 | 17.6 | 4,676 | 45 | closed by hand |
| 03-d0.1 | distance 0.1 | 52 | 16.7 | 14.7 | 18.8 | 4,405 | 39 | closed by hand |
| 04-far | distance 0.3, far versions off | 39 | 17.8 | 13.2 | 19.9 | 2,730 | 39 | closed by hand |
| 05-cap100 | as 04, objects to 100 m | 36 | 17.2 | 14.0 | 20.6 | 2,953 | 37 | closed by hand |
| 06-cache | as 05, SSD cache filled, a longer drive | 94 | 14.7 | 13.1 | 15.7 | 4,416 | 46 | closed by hand |
| 07-nowater-still | as 06, no water; mostly not driving | 109 | 13.9 | 13.3 | 14.6 | 3,590 | 38 | closed by hand |
| 08-nowater | as 07, driving | 36 | 13.5 | 11.0 | 15.9 | 2,421 | 50 | closed by hand |
| 09-timer | roads 1.0, objects to 150 m, no water, with the card timer on (it makes everything slower) | 49 | 4.5 | 4.1 | 4.9 | 6,251 | 62 | closed by hand |
| 10-roads0.6 | roads 0.6, objects to 100 m, small things cut more, no water | 56 | 14.7 | 11.6 | 16.7 | 3,639 | 44 | closed by hand |
| 11-all-nowater | roads 0.6, objects to 100 m, drop behind, fast order, look ahead, lamp and sun shadows, no water | 216 | 18.0 | 12.8 | 25.8 | 1,985 | 35 | closed by hand |
| 12-all-nowater | as 11, another session | 72 | 16.8 | 13.7 | 21.3 | 3,129 | 40 | closed by hand |
| 13-all-water-first | as 11 with water, the first water cut (it did not work: the whole sea was drawn) | 23 | 15.9 | 14.7 | 19.1 | 3,414 | 43 | closed by hand |
| 14-all-water | as 11 with water to 200 m: the settings of this release | 44 | 14.9 | 12.7 | 17.6 | 3,067 | 47 | closed by hand |
| 15-f1-cold | the F1 version, first start, every shader made again (other defaults than now) | 45 | 5.0 | 0.3 | 16.1 | 3,325 | 50 | closed by hand |

Not in the table, as they never got to a steady world: two runs with a nearer camera cut-off. One stopped after a few seconds in the world and
was ended by the title itself; the other never left the loading screen. The setting was removed.

## What this shows, and what not

- The release's settings are run **14**: **14.9 fps** (44 lines, under ten minutes). The 18 fps are run 11: the same **without water**.
- Against run 01 that is 13.0 to 14.9 with the sea drawn near, 13.0 to 17 or 18 without it. Runs 06, 08 and 10 show that the same kind of
  settings also gave 13.5 to 14.7 on other drives.
- Runs 01 to 14 were made with the diagnostics build and a script that made the same changes to the title's code. The F1 version
  of this release has only been started once (run 15), with every shader made again.
- All runs were closed by hand, without a crash. Other runs with other settings, before these, did crash.
- No run here was made by anyone but us. A second PC (RTX 3060 Ti) has two starts, described in the
  [README](../README.md#what-we-measured); one of them ended in a crash.
