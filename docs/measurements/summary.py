"""The table in docs/measurements.md, from fps-lines.txt: python docs/measurements/summary.py

World lines only: more than 500 draws a frame. Middle value (the upper one of two), 10% and 90%."""
import csv
import os

here = os.path.dirname(os.path.abspath(__file__))
runs = {}
with open(os.path.join(here, 'fps-lines.txt'), encoding='utf-8') as f:
    for row in csv.DictReader(f):
        if int(row['draws_per_frame']) > 500:
            runs.setdefault(row['run'], []).append((float(row['fps']), float(row['cpu_preparing_ms']), int(row['draws_per_frame'])))
print('run, lines, fps middle, 10%, 90%, draws, cpu ms')
for name, lines in runs.items():
    fps = sorted(x[0] for x in lines)
    n = len(fps)
    print(name, n, fps[n // 2], fps[n // 10], fps[n * 9 // 10], sorted(x[2] for x in lines)[n // 2], sorted(x[1] for x in lines)[n // 2], sep=', ')
