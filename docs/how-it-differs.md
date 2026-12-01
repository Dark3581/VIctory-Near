# How VIctory Near differs, and why

Compared with [VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA) at `e1f2eb60`, the commit this
repository began as: about 11,400 lines added and 1,300 removed in 64 files, counting tests and docs.

## The idea

The projects this stands on make the title run **as it is**, and make running it faster. On a PC with 8 GB of card
memory, 32 GB of RAM and a hard disk that was not enough: the card was full, the disk had thousands of
reads waiting, and the processor prepared 6,200 draws a frame, many of them for things a kilometre away or behind
the player.

So this build adds a second question: **does it have to be loaded and drawn at all?** Three layers answer it, and they
are separate. You can use any of them without the others.

| Layer | What it does | Where you set it |
| --- | --- | --- |
| 1. Ask for less | the title itself asks for, and draws, only what is near | F1, the `NEAR:` lines |
| 2. Wait less | what it does ask for comes sooner | F1, `GAME ON SSD: CACHE`; the rest is always on |
| 3. Cost less | what is drawn takes less memory and processor time | always on |

## 1. Ask for less: the near settings

| Setting | What the title does by itself | What we change | Why |
| --- | --- | --- | --- |
| Distance | multiplies every detail distance by a scale of 1.0 | the scale, down to 0.1 | one number that shrinks nearly everything; the least its own settings take is 0.1 |
| Roads and buildings | the same scale as a bush | a scale of its own | with one low scale for all, roads came late or were missing |
| Far versions | keeps simple stand-ins to the horizon | all but off | at a low scale they were odd shapes in the distance, and draws |
| Objects up to | draws what its distances allow | a hard limit in metres, in its culling | the scale alone left large things drawn from far away |
| Water up to | draws the whole sea | leaves out the parts of its water grid that are too far | the sea is one large surface the scale does not touch |
| Drop behind | keeps full detail all round you | does not ask for it behind you | that is room in the card's memory for what you see |
| Fast driving order | one order at any speed | above 15 m/s: far versions, then roads and ground, small things last | at speed roads were missing while small things were being loaded (what we saw, not a measurement) |
| Look ahead | measures from where you are | from where you are in one second | what arrives late arrives where you still need it |
| Lamp shadows, sun shadow | 12 lamps, its own sun distance | 4 lamps, 100 m | every shadow draws the objects again |

How: the bytes of the title's code are changed **in memory**, before it runs. The files on disk are not
touched. Each change names the bytes it expects and is left out if they are not there, and the whole set is only made
for the one version it was found in. It is in [`near.rs`](../crates/victory-game/src/near.rs), with tests.

What it costs: things pop in, the horizon is empty, and [the known problems](../README.md#what-we-measured).

## 2. Wait less: the disk

The measurement behind this: on a 7200 rpm disk one 26-minute run made 530,337 reads, and the disk served about 130 a
second. A request's time was almost all waiting for its turn.

| What | Before | Here |
| --- | --- | --- |
| Order of reads | queue by queue | one sweep over the disk across all queues, neighbours read together |
| Small and large | alike | small reads first, large ones held to 8 threads |
| Textures you are looking at | as any other | their reads go before the other large ones |
| SSD cache (off until F1) | none | what was read is kept on the fast drive, checked by a hash when read back |
| `cache-fill` | none | fills that cache with the title closed, from a record of earlier runs |

With the cache filled, the typical wait went from 1 to 10 seconds to 0.003 to 0.05 seconds, for places
seen before.

## 3. Cost less: card memory, RAM, processor

- **Card memory.** Textures no shader looked at for 10 seconds are let go (the switch is upstream's; here it is on, with a freeze fixed). A texture that comes back is protected for
  longer each time (1, 2, 4, 8 minutes), because letting go of the wrong ones cost more than it gave: in one drive
  192,296 copies went and about 120,000 came back.
- **RAM.** Spare send buffers are smaller on PCs of 32 GB or less, the driver's shader cache is let out of the
  working set (12.9 of 20.9 GB was that kind of memory in one run), and windows of title memory are shared.
- **Processor.** Fewer waits for the card in the thread that sends frames, about 8,500 pointless lookups a frame
  less, and constant-buffer fills read in fewer copies (there were some 10,900 a frame).
- **Picture.** A texture still on its way is gray, not see-through: buildings were missing while theirs waited.

## Settings that differ from VIctory-NVIDIA's

Besides the `NEAR:` lines, these defaults are the ones our measurements were made with. They are **not** improvements we
can prove, and some are a step back; they are here so that the numbers can be repeated.

| Setting | VIctory-NVIDIA | Here | Note |
| --- | --- | --- | --- |
| `VICTORY_NAN_SCRUB` | on | off | upstream's fix for black blobs. Part of how shaders are made: changing it makes them all again |
| `VICTORY_BVH_MISS` | on | off | upstream's fix for purple plants; the same holds |
| `VICTORY_AMBIENT_SPECULAR` (F1: REFLECTION ESTIMATE) | off | on | upstream turned it off: some vehicles took a wrong colour |
| `VICTORY_TEXTURE_CATCHUP` / `_STAGE_MS` | 1 / 24 | 0 / 32 | |
| `VICTORY_PIPELINE_WORKERS` / `_LOWEST` / `_SLOW` | automatic | 12 / 0 / 0 | shaders are made faster, at the cost of the rest of the PC |
| `VICTORY_TEXSPK_PASS_MS`, `_PASSES_HOT`, `_HELPER_PRIORITY` | 8, 1, 1 | not set | |
| `START.cmd` | | `--series-s --dlss performance` | 960x540, upscaled to 1920x1080 |

Any of them: `START.cmd --set VICTORY_NAN_SCRUB=1`.

## What we tried and took out

- **A nearer camera cut-off.** It froze the title in both runs.
- **Textures a level coarser when the card is full.** The card's driver stopped the program (device removed).
- **Smaller windows of title memory.** They saved no RAM and made 47,730 windows again instead of 1,425.
- **Deeper disk queues.** 32 reads at once were slower each (56.6 ms against 34.0) and gave no more.

## Where it stands

- **Better:** about 13 fps became 15 with the sea drawn near and 17 to 18 without it on our PC, draws a frame fell from 6,172 to between 2,000 and 3,100,
  and seconds with a stutter fell from 6% to 2 to 3% of the seconds in most runs.
- **Not there:** 30 fps. Roads can be missing for a moment at speed. The card's memory is still nearly full at 8 GB.
- **Not known:** anything on cards we do not have. [Test reports](testing.md) are what decides what comes next.

If your PC runs VIctory-NVIDIA well, use VIctory-NVIDIA. This is for the ones that do not.
