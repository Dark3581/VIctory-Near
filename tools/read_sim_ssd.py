"""The block cache against the read records: what the background fill
costs the hard disk, and how many first reads of a session find their
blocks (those of the earlier record, plus each miss's window kept).

Usage: python -I tools/read_sim_ssd.py [folder with reads*.txt]
"""
import os
import sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from read_sim import parse, blocks, hdd_s, by_time, records_dir, KB, MB, GB
base = records_dir()
run3 = parse(os.path.join(base, 'reads.run3.txt'))
run4 = parse(os.path.join(base, 'reads.run4.txt'))
latest = parse(os.path.join(base, 'reads.txt'))
BS = 64 * KB

def sweep(bl, gap_blocks, most_blocks):
    """bl: set of (file, block) -> runs [(file, b0, b1)] joined within gap."""
    runs = []
    for f, b in sorted(bl):
        if runs and runs[-1][0] == f and b - runs[-1][2] <= gap_blocks + 1 and b - runs[-1][1] < most_blocks:
            runs[-1][2] = b
        else:
            runs.append([f, b, b])
    return runs

lb = blocks(latest)
print('latest union blocks', len(lb), f'{len(lb)*BS/GB:.2f} GiB')
for most in (64, 16):
    for gap in (0, 4, 8, 16):
        runs = sweep(lb, gap, most)
        nb = sum((r[2] - r[1] + 1) * BS for r in runs)
        print(f'fill sweep gap {gap*64} KiB runs<={most*64//1024} MiB: reads {len(runs)} bytes {nb/GB:.2f} GiB hdd {hdd_s(len(runs), nb)/60:.1f} min (a seek per read)')

# value of writing gap blocks: run3 union, run4 new ranges
b3 = blocks(run3)
app4 = [r for r in run4 if r[4] == 1]
for gap in (0, 4, 8, 16):
    runs = sweep(b3, gap, 64)
    cov = set()
    for f, a, z in runs:
        for b in range(a, z + 1):
            cov.add((f, b))
    hit = sum(1 for r in app4 if all((r[1], b) in cov for b in range(r[2] // BS, (r[2] + r[3] - 1) // BS + 1)))
    print(f'gap {gap*64} KiB: cached blocks {len(cov)*BS/GB:.2f} GiB; run4 new ranges in them {hit}/{len(app4)} = {hit/len(app4):.1%}')

# SSD cache capped: how much of the known union a cap holds, and first-touch hits within a session with fill-on-miss
for cap in (20, 40, 60):
    print(f'cap {cap} GB holds {min(1, cap*1e9/(len(lb)*BS)):.0%} of the known blocks ({len(lb)*BS/1e9:.1f} GB)')

# In-session read-around into the SSD (fill on miss, aligned window), run4's new ranges, cache starting with run3 blocks
tr = by_time(app4)
for w in (64 * KB, 128 * KB, 256 * KB):
    have = set((f, b * BS // w) for f, b in b3) if w == BS else None
    known = set()
    for f, b in b3:
        known.add((f, b))
    hits = acc = nb = 0
    for t, f, o, n, _ in tr:
        bs = range(o // BS, (o + n - 1) // BS + 1)
        if all((f, b) in known for b in bs):
            hits += 1
            continue
        acc += 1
        w0 = (o // w) * w
        w1 = ((o + n - 1) // w + 1) * w
        nb += w1 - w0
        for b in range(w0 // BS, w1 // BS):
            known.add((f, b))
    print(f'run4 first touches, SSD with run3 blocks + fill on miss window {w//KB} KiB: hits {hits/len(tr):.1%} hdd accesses {acc} ({1-acc/len(tr):.0%} fewer) hdd {hdd_s(acc, nb):.0f}s vs {hdd_s(len(tr), sum(r[3] for r in tr)):.0f}s; SSD grows {(len(known)-len(b3))*BS/GB:.2f} GiB')
