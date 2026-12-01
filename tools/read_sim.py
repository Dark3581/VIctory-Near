"""Offline simulator over victory read records (pure Python 3.13).

Usage: python -I tools/read_sim.py [folder with reads*.txt]
(default: %LOCALAPPDATA%/victory).

The record (`# victory read record 1`) holds first touches only: each `R`
line is a byte range no earlier line held, joined with contiguous reads of
the same file within 2 s, stamped with the session time of its first read.
Each copy is cumulative: a compacted union of all earlier sessions (sorted
by time), then the ranges the last session added (time restarts).

HDD model (stated, not measured): every access = one seek of SEEK_MS plus
len / SEQ_MBPS. One recorded range = one access.
"""
import bisect
import collections
import os
import sys

SEEK_MS = 9.0
SEQ_MBPS = 150.0
KB = 1024
MB = 1024 * 1024
GB = 1024 * MB


def hdd_s(accesses, nbytes):
    return accesses * SEEK_MS / 1000 + nbytes / (SEQ_MBPS * 1e6)


def parse(path):
    """-> (paths by local id, [(t, path, off, len, segment)]) segment 0: compacted, 1: appended."""
    files = {}
    out = []
    seg = 0
    prev = -1.0
    with open(path, encoding='utf-8') as f:
        first = f.readline().rstrip('\n')
        assert first == '# victory read record 1', first
        for line in f:
            if not line.endswith('\n'):
                break
            p = line.rstrip('\n').split('\t')
            if p[0] == 'F':
                files[p[1]] = p[2]
            elif p[0] == 'R':
                t = float(p[1])
                if t < prev - 1.0:
                    seg = 1
                prev = t
                out.append((t, files[p[2]], int(p[3]), int(p[4]), seg))
    return out


def by_time(rs):
    return sorted(rs, key=lambda r: (r[0], r[1], r[2]))


# (a) locality -------------------------------------------------------------

def next_distance(trace):
    """For each read, |gap| from its end to the next read of the same file (time order)."""
    last = {}
    dists = []
    for t, f, o, n, _ in trace:
        if f in last:
            pe = last[f]
            dists.append(abs(o - pe) if o >= pe else abs(pe - o))
        last[f] = o + n
    return dists


def share_within(dists, limits):
    n = len(dists) or 1
    return [sum(1 for d in dists if d <= L) / n for L in limits]


class Lru:
    def __init__(self, cap_blocks):
        self.cap = cap_blocks
        self.d = collections.OrderedDict()

    def has(self, k):
        if k in self.d:
            self.d.move_to_end(k)
            return True
        return False

    def put(self, k):
        self.d[k] = True
        self.d.move_to_end(k)
        while len(self.d) > self.cap:
            self.d.popitem(last=False)


def read_around(trace, window, cache_bytes):
    """Aligned windows of `window` bytes kept in an LRU of `cache_bytes`.
    Returns (hits, accesses, bytes_read, hdd_seconds)."""
    lru = Lru(max(1, cache_bytes // window))
    hits = acc = nb = 0
    for t, f, o, n, _ in trace:
        b0, b1 = o // window, (o + n - 1) // window
        missing = [b for b in range(b0, b1 + 1) if not lru.has((f, b))]
        if not missing:
            hits += 1
            continue
        # one access from the first to the last missing block
        acc += 1
        nb += (missing[-1] - missing[0] + 1) * window
        for b in range(missing[0], missing[-1] + 1):
            lru.put((f, b))
    return hits, acc, nb, hdd_s(acc, nb)


# (b) working set ----------------------------------------------------------

def blocks(rs, bs=64 * KB):
    s = set()
    for t, f, o, n, _ in rs:
        for b in range(o // bs, (o + n - 1) // bs + 1):
            s.add((f, b))
    return s


# (c) prefetch along the recorded order ------------------------------------

def plan_cost_curve(trace, window_s=5.0, gap=512 * KB, most=64 * MB):
    """The read_load plan (5 s windows, file/offset sort, join within gap):
    per window (record start time, bytes, accesses, hdd seconds)."""
    out = []
    i = 0
    tr = sorted(trace, key=lambda r: r[0])
    while i < len(tr):
        end = tr[i][0] + window_s
        j = i
        while j < len(tr) and tr[j][0] < end:
            j += 1
        w = sorted(tr[i:j], key=lambda r: (r[1], r[2]))
        runs = []
        for t, f, o, n, _ in w:
            if runs and runs[-1][0] == f and o <= runs[-1][2] + gap and max(o + n, runs[-1][2]) - runs[-1][1] <= most:
                runs[-1][2] = max(runs[-1][2], o + n)
            else:
                runs.append([f, o, o + n])
        nb = sum(r[2] - r[1] for r in runs)
        out.append((tr[i][0], nb, len(runs), hdd_s(len(runs), nb)))
        i = j
    return out


def records_dir():
    if len(sys.argv) > 1:
        return sys.argv[1]
    return os.path.join(os.environ.get('LOCALAPPDATA', '.'), 'victory')


def main():
    base = records_dir()
    names = ['reads.run1.txt', 'reads.run3.txt', 'reads.run4.txt', 'reads.txt']
    recs = {n: parse(os.path.join(base, n)) for n in names}
    for n, rs in recs.items():
        c = sum(1 for r in rs if r[4] == 0)
        print(f'{n}: ranges={len(rs)} compacted={c} appended={len(rs)-c} '
              f'bytes={sum(r[3] for r in rs)/GB:.2f} GiB appended_bytes={sum(r[3] for r in rs if r[4])/GB:.3f} GiB '
              f'appended_last_s={max([r[0] for r in rs if r[4]] or [0]):.0f}')
    latest = recs['reads.txt']
    run1 = recs['reads.run1.txt']
    run4 = recs['reads.run4.txt']

    traces = {
        'A run1 compacted (26-min run(s) before 2026-11-27 22:02)': by_time([r for r in run1 if r[4] == 0]),
        'B run4 appended (42-min drive 2026-11-28 02:20, new ranges only)': by_time([r for r in run4 if r[4] == 1]),
    }
    # C: what sessions after run4 added (union difference at range granularity)
    run4keys = set((r[1], r[2], r[3]) for r in run4)
    later = [r for r in latest if (r[1], r[2], r[3]) not in run4keys]
    print(f'latest minus run4 (exact ranges not in run4): {len(later)} ranges, {sum(r[3] for r in later)/GB:.2f} GiB')

    # read sizes
    for name, tr in traces.items():
        lens = sorted(r[3] for r in tr)
        n = len(lens)
        print(f'\n== {name}: {n} ranges, {sum(lens)/GB:.2f} GiB, median {lens[n//2]/KB:.0f} KiB, '
              f'<=16K {sum(1 for l in lens if l <= 16*KB)/n:.0%}, <=64K {sum(1 for l in lens if l <= 64*KB)/n:.0%}')
        d = next_distance(tr)
        lim = [64 * KB, 256 * KB, MB, 4 * MB]
        sh = share_within(d, lim)
        print('  next read of the same file within 64K/256K/1M/4M: ' + ' / '.join(f'{s:.1%}' for s in sh))
        base_acc = len(tr)
        base_b = sum(r[3] for r in tr)
        print(f'  baseline (one access per range): accesses={base_acc} bytes={base_b/GB:.2f} GiB hdd={hdd_s(base_acc, base_b):.0f} s')
        for w in (64 * KB, 128 * KB, 256 * KB, 512 * KB, MB):
            row = []
            for c in (1 * GB, 2 * GB, 4 * GB):
                h, a, b, s = read_around(tr, w, c)
                row.append(f'{c//GB}G: hit {h/len(tr):.1%} seeks -{1-a/base_acc:.0%} read {b/GB:.1f}G hdd {s:.0f}s')
            print(f'  window {w//KB:>4} KiB | ' + ' | '.join(row))

    # (b) working set
    print('\n== working set, 64 KiB blocks')
    prev = None
    for n in names:
        rs = recs[n]
        bl = blocks(rs)
        app = blocks([r for r in rs if r[4] == 1])
        msg = f'{n}: union {len(bl)*64/1024/1024:.2f} GiB in blocks ({sum(r[3] for r in rs)/GB:.2f} GiB bytes); last session added {len(app)*64/1024/1024:.2f} GiB of blocks'
        if prev is not None:
            msg += f'; new blocks vs previous copy {len(bl - prev)*64/1024/1024:.2f} GiB; previous copy share kept {len(prev & bl)/len(prev):.1%}'
        print(msg)
        prev = bl
    # Block-level: how many of a session's new ranges already had their 64K block known
    for n_prev, n_cur in (('reads.run3.txt', 'reads.run4.txt'),):
        pb = blocks(recs[n_prev])
        app = [r for r in recs[n_cur] if r[4] == 1]
        inb = sum(1 for r in app if all((r[1], b) in pb for b in range(r[2] // (64 * KB), (r[2] + r[3] - 1) // (64 * KB) + 1)))
        print(f'{n_cur} appended ranges whose 64K blocks the previous copy already held: {inb}/{len(app)} = {inb/len(app):.1%}')

    # (d) files
    print('\n== files (latest union)')
    by = collections.defaultdict(lambda: [0, 0])
    for t, f, o, n, _ in latest:
        by[f][0] += 1
        by[f][1] += n
    tot_r = sum(v[0] for v in by.values())
    tot_b = sum(v[1] for v in by.values())
    rows = sorted(by.items(), key=lambda kv: -kv[1][1])
    for f, (r, b) in rows[:12]:
        try:
            size = os.path.getsize(f)
        except OSError:
            size = 0
        print(f'  {os.path.basename(f):40s} ranges {r:7d} ({r/tot_r:5.1%})  bytes {b/GB:6.2f} GiB ({b/tot_b:5.1%})  file {size/GB:7.2f} GiB  touched {b/size if size else 0:5.1%}')
    print('  by ranges: ' + ', '.join(f'{os.path.basename(f)} {v[0]/tot_r:.1%}' for f, v in sorted(by.items(), key=lambda kv: -kv[1][0])[:6]))

    # (c) plan cost along the recorded order of the latest union
    print('\n== read-ahead plan along the record (latest union, 5 s windows)')
    curve = plan_cost_curve([r for r in latest if r[4] == 0])
    cum_b = cum_s = 0.0
    marks = [30, 60, 120, 180, 300, 600, 1200, 2400, 4100]
    mi = 0
    for t0, nb, acc, s in curve:
        cum_b += nb
        cum_s += s
        while mi < len(marks) and t0 >= marks[mi]:
            print(f'  record time < {marks[mi]:5d} s: {cum_b/GB:6.2f} GiB, hdd {cum_s:6.0f} s for the reader alone')
            mi += 1
    print(f'  all: {cum_b/GB:.2f} GiB, hdd {cum_s:.0f} s')
    # How much of the record precedes t
    early = sorted(r[0] for r in latest if r[4] == 0)
    for T in (60, 120, 300):
        k = bisect.bisect_left(early, T)
        print(f'  ranges first read before {T} s: {k} ({k/len(early):.1%})')


if __name__ == '__main__':
    main()
