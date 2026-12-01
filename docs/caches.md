# Preload and the caches

There are two kinds, and they do different things. Both are under `%LOCALAPPDATA%\victory\cache`
(`VICTORY_CACHE_DIR` names another folder). Everything in it can be made again; **saves are not
in it** (they are in `%LOCALAPPDATA%\victory\data`).

| Folder | What | On the PC of the table |
| --- | --- | --- |
| `shaders` | the title's shaders, translated | not measured |
| `pipelines` | those shaders made ready for this card and driver | 0.3 GB |
| `images` | the title's code, unpacked for running | 2.0 GB |
| `blocks` | the SSD cache: pieces of the package that were read (only if turned on) | 33 GB (set to 32) |

**Shaders and pipelines** are why the first start is slow. Nothing is in them at first, so each
new place waits for its shaders: very low fps, a busy processor, then better. They are kept, so
the same place is faster the next time.

- To do most of it ahead: **play into the world once**, then F1, `PRELOAD SHADERS` (it closes the title,
  works for a while, and starts the title again). It makes what your runs drew with, a few thousand
  pipelines, not the 88,000 the title has; runs behind your other programs on half of the processor; stopped
  halfway, it goes on where it was. `START.cmd --preload` is the same.
- Everything, once, overnight: `victory.exe preload --all "<the title's folder>"` with the title closed. That
  is 50 to 70 minutes on the PC of the table and longer on older processors.
- **Keep the program in one folder.** The driver keeps what it made by the program's path: moved or unpacked
  elsewhere, much of it is made again.
- A new graphics driver, or a build that translates differently, needs part or all of it again. So do some
  switches ([which](testing.md#getting-the-same-result)).
- The driver keeps its own cache as well. Give it room: NVIDIA Control Panel, Manage 3D settings,
  Shader Cache Size, 10 GB or more. (We did not measure what that changes.)

**The SSD cache** helps only with a package on a **hard disk**. With the package on an SSD leave it
off: it only costs room.

- F1, `GAME ON SSD: CACHE`, 8, 16 or 32 (GB), save, start again. It is on the drive Windows is
  on, grows as you play up to that size, and stops growing while that drive has under 10 GB free.
  Full, it lets pieces not used lately go for new ones.
- It keeps what you were near, so a **new** place is still read from the hard disk the first time.
- To fill it ahead, after a run or two, with the title closed, in a Command Prompt in this folder
  (both lines in the same window; the size is the one set in F1):

  ```
  set VICTORY_BLOCK_CACHE_GB=32
  victory.exe cache-fill "%LOCALAPPDATA%\victory\reads.txt"
  ```

- Turned off, its files stay. To get the room back, delete the `blocks` folder with the title closed.
