"""Per-log totals from the 'read load: last 5 s' and dstorage lines.

Usage: python -I tools/read_logsum.py "<LOCALAPPDATA>/victory/logs/victory-nvidia-*.log"
"""
import re, sys, glob, os

ANSI = re.compile(r'\x1b\[[0-9;]*m')
KV = re.compile(r'(\w+)=("([^"]*)"|\S+)')


def kv(line):
    out = {}
    for m in KV.finditer(line):
        out[m.group(1)] = m.group(3) if m.group(3) is not None else m.group(2)
    return out


def num(v):
    try:
        return float(v)
    except (TypeError, ValueError):
        return 0.0


def main(paths):
    for p in paths:
        tot = dict(ram_reads=0, ram_mb=0, disk_reads=0, disk_mb=0, lines=0)
        last = {}
        reqs = 0
        lat_lines = 0
        p95s = []
        merged = dict(merged_reads=0, requests_in_them=0, mb=0)
        with open(p, encoding='utf-8', errors='replace') as f:
            for line in f:
                if 'read load: last 5 s' in line:
                    line = ANSI.sub('', line)
                    d = kv(line)
                    tot['lines'] += 1
                    for k in ('ram_reads', 'ram_mb', 'disk_reads', 'disk_mb'):
                        tot[k] += num(d.get(k))
                    last = d
                elif 'dstorage: latency in the last' in line:
                    line = ANSI.sub('', line)
                    d = kv(line)
                    lat_lines += 1
                    reqs += num(d.get('requests'))
                    rm = d.get('request_ms', '0/0/0').split('/')
                    if len(rm) == 3:
                        p95s.append(int(num(rm[1])))
                elif 'requests read together' in line:
                    line = ANSI.sub('', line)
                    d = kv(line)
                    for k in merged:
                        merged[k] += num(d.get(k))
        if tot['lines'] == 0 and lat_lines == 0:
            continue
        p95s.sort()
        med95 = p95s[len(p95s) // 2] if p95s else 0
        print(f"{os.path.basename(p)}: readload_lines={tot['lines']} (~{tot['lines']*5/60:.0f} min) "
              f"ram_reads={tot['ram_reads']:.0f} ram_mb={tot['ram_mb']:.0f} disk_reads={tot['disk_reads']:.0f} disk_mb={tot['disk_mb']:.0f} "
              f"| title_mb={tot['ram_mb']+tot['disk_mb']:.0f} | prefetched_mb={last.get('prefetched_mb')} behind_mb={last.get('behind_mb')} "
              f"| dstorage requests={reqs:.0f} latency_lines={lat_lines} median_p95_ms={med95} | merged={merged}")


if __name__ == '__main__':
    main(sorted(glob.glob(sys.argv[1])))
