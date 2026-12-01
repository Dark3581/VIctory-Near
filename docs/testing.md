# Testing VIctory Near

What we measured is in the [README](../README.md#what-we-measured). Reports from other PCs are
welcome: an issue of the kind **Test report**.

## How to test it

You need the title's version named above and the NVIDIA DLSS files
(the first start asks to fetch them from NVIDIA's GitHub, about 70 MB; `victory.exe get-dlss` later). Use the same save and, as near as you can,
the same route each time.

START.cmd begins as the table was measured: the Series S profile, rendered at 960x540, DLSS
performance (what you save in F1 replaces that). Shaders are made the
first time a place is seen, so measure from the second start on (`PRELOAD SHADERS` in F1 does
much of it ahead).

1. **Start** it (START.cmd), load into the world, go to one spot outside, stand still for one
   minute. Press **F3** for the stats panel (fps, frame times).
2. **Compare.** F1, set every `NEAR:` line to its last value (`THE GAME`, `AS THE DISTANCE` or `OFF`), `SAVE FOR NEXT START`, close the
   title and start it again. Stand in the same spot for one minute, then drive the same route.
3. Put the tested values back (they are the first value of each line) and repeat.
4. **Hard disk?** Set `GAME ON SSD: CACHE` to 16 or 32 and play as usual: each place gets
   faster the next time. See [the caches](caches.md) for filling it ahead.
5. The whole PC lags? Compare with
   `START.cmd --set VICTORY_PROCESS_PRIORITY=normal --set VICTORY_PIPELINE_WORKERS=4`:
   no priority over other programs and fewer shader threads (places fill in more slowly).
6. Near water, compare `NEAR: WATER UP TO` 200 m with `THE GAME` and with `NONE`.

The console window says `near settings  ...` (what was applied; `left out: ...` says why not)
and a `title patch    +0x...` line for each change.

In the log (`%LOCALAPPDATA%\victory\logs`, the newest file) look for:

- its first line: every setting of that start. Compare it with the other PC's first line before
  comparing anything else.
- lines with `fps,`: frames a second and draws a frame.
- `block cache: last 30 s`: hits and misses of the SSD cache.
- `dstorage: latency in the last ...`: how long the title waits for data
  (median / 95th percentile / most, in ms).

If something is wrong, set the line you suspect to `THE GAME` and start again, then attach
the newest log (it contains your Windows user name, in paths). If a start dies: start it with
the settings off once (`SAVE FOR NEXT START` after setting the lines) and say which line
makes the difference.

## Getting the same result

The settings START.cmd uses are the ones of the measured runs: do not change any until the
first good run. What made two starts of the same program differ:

- **The first start with new settings makes every shader again.** One such start on the PC of the table:
  0.1 to 0.7 fps in the world for the first minute, then 3 to 17 for four more, with about
  1,000 shader programs to make. The `fps,` line counts them (`... being made`); do not
  judge the speed before that number is near 0. Some switches are part of how a shader is
  made (for example `VICTORY_BVH_MISS`, `VICTORY_NAN_SCRUB`): changing one starts this over.
- **DLSS files missing**: the scene is then rendered at 1280x720, not 960x540.
- **The SSD cache**: off unless turned on in F1; empty at first (see [the caches](caches.md)).
- **The settings file.** A `victory-settings.txt` beside `victory.exe` is used if there is one, else
  `%LOCALAPPDATA%\victory\victory-settings.txt`. The window says at the start which one was read, and F1 saves to
  the same. Change it with the title closed. `--set` on the command line goes over it.
- **Saves** are under `%LOCALAPPDATA%\victory\data` unless `VICTORY_DATA_DIR` names another
  folder before START.cmd.

Differences from VIctory-NVIDIA's own defaults, kept because the measurements had them: the
reflection estimate is on (upstream turned it off: some vehicles took a wrong colour), the NaN
and ray clean-up switches above are off, and 12 threads make shaders.
