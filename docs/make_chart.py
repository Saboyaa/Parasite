#!/usr/bin/env python3
"""Frequency-switch timeline chart from scenario N runs.

Input (not committed, they hold local process names): docs/data/freq-report-*.txt and
docs/data/freq-switches-*.txt, copied from `KEEP=1 ./run.sh n`.
Output: docs/freq-switch.csv (aggregated counts) and docs/freq-switch-{light,dark}.svg.
"""
import bisect, csv, glob, os, re

HERE = os.path.dirname(os.path.abspath(__file__))
BIN_US, MAX_US = 10, 200
CAUSES = [("interrupt", "IPI from the kernel"), ("hidden_kernel", "untraced kernel work"), ("slow_clock", "core clock stopped"), ("other", "other causes")]
THEMES = {
    "light": dict(bg="#ffffff", text="#191919", text2="#666666", grid="#e6e6e6", c=["#257de0", "#f47230", "#00b894", "#b8b8b8"]),
    "dark": dict(bg="#0d1117", text="#efefef", text2="#9c9c9c", grid="#2a2f37", c=["#338ced", "#e76624", "#00a888", "#5b6068"]),
}

def load():
    counts = [[0] * len(CAUSES) for _ in range(MAX_US // BIN_US)]
    runs = switches = 0
    for rep in sorted(glob.glob(os.path.join(HERE, "data", "freq-report-*.txt"))):
        sw_file = rep.replace("freq-report-", "freq-switches-")
        sw = sorted(int(l.split()[0]) for l in open(sw_file))
        lines = open(rep).read().split("## slow")[1].splitlines()[1:]
        rows = [l.split() for l in lines]
        # TSC cycles per ns, from the report's own duration column
        f = next(int(r[5]) / (int(r[1]) - int(r[0])) for r in rows if int(r[1]) > int(r[0]))
        for r in rows:
            start = int(r[0])
            i = bisect.bisect_right(sw, start) - 1
            if i < 0: continue
            lag_us = (start - sw[i]) * f / 1000
            if lag_us >= MAX_US: continue
            cause = r[-1]
            if cause == "interrupt" and "call_function" not in r[-2]: cause = "other"
            k = next((j for j, (c, _) in enumerate(CAUSES) if c == cause), len(CAUSES) - 1)
            counts[int(lag_us // BIN_US)][k] += 1
        runs += 1; switches += len(sw)
    return counts, runs, switches

def svg(counts, runs, switches, t):
    W, H, L, R, T, B = 820, 430, 64, 24, 122, 56
    pw, ph = W - L - R, H - T - B
    top = max(sum(c) for c in counts)
    ymax = next(v for v in (10, 20, 25, 50, 100, 150, 200, 250, 300, 400, 500, 1000) if v >= top)
    n = len(counts); bw = pw / n; gap = 3
    y = lambda v: T + ph - v / ymax * ph
    o = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" font-family="-apple-system,Segoe UI,Helvetica,Arial,sans-serif" role="img" aria-labelledby="t d">',
         f'<title id="t">What happens on a core after its frequency is changed</title>',
         f'<desc id="d">Slow operations by time since a frequency switch, {runs} runs, {switches} switches. 0 to 50 microseconds: IPI and untraced kernel work. 50 to 125 microseconds: core clock stopped.</desc>',
         f'<rect width="{W}" height="{H}" fill="{t["bg"]}"/>',
         f'<text x="{L}" y="28" font-size="17" font-weight="600" fill="{t["text"]}">What happens on a core after its frequency is changed</text>',
         f'<text x="{L}" y="48" font-size="12.5" fill="{t["text2"]}">Slow operations by time since the switch, as the parasite explained them · {runs} runs, {switches} switches · i7-1265U, core 2</text>']
    # legend
    lx = L
    for j, (_, label) in enumerate(CAUSES):
        o.append(f'<rect x="{lx}" y="62" width="11" height="11" rx="2" fill="{t["c"][j]}"/><text x="{lx + 16}" y="72" font-size="12" fill="{t["text"]}">{label}</text>')
        lx += 22 + len(label) * 6.6
    # grid and y axis
    for k in range(0, 5):
        v = ymax * k / 4; yy = y(v)
        o.append(f'<line x1="{L}" x2="{W - R}" y1="{yy:.1f}" y2="{yy:.1f}" stroke="{t["grid"]}" stroke-width="1"/>')
        o.append(f'<text x="{L - 8}" y="{yy + 4:.1f}" font-size="11" text-anchor="end" fill="{t["text2"]}">{int(v)}</text>')
    o.append(f'<text x="16" y="{T + ph / 2}" font-size="11.5" fill="{t["text2"]}" transform="rotate(-90 16 {T + ph / 2})" text-anchor="middle">slow operations</text>')
    # phase brackets
    for a, b, label in [(20, 50, "kernel applies it (IPI)"), (60, 110, "clock stops")]:
        x0, x1 = L + a / BIN_US * bw + 2, L + b / BIN_US * bw - 2
        o.append(f'<path d="M{x0:.1f} {T - 4} v-6 H{x1:.1f} v6" fill="none" stroke="{t["text2"]}" stroke-width="1"/>')
        o.append(f'<text x="{(x0 + x1) / 2:.1f}" y="{T - 14}" font-size="11.5" text-anchor="middle" fill="{t["text"]}">{label}</text>')
    # stacked bars: 2px surface gap between segments, 4px rounded top
    for i, c in enumerate(counts):
        x = L + i * bw + gap / 2; w = bw - gap; base = 0
        segs = [(j, v) for j, v in enumerate(c) if v > 0]
        for s, (j, v) in enumerate(segs):
            y0, y1 = y(base), y(base + v)
            h = max(y0 - y1 - (2 if s < len(segs) - 1 else 0), 1)
            title = f'{i * BIN_US}–{(i + 1) * BIN_US} µs: {CAUSES[j][1]} {v}'
            if s == len(segs) - 1 and h > 4:
                r = 4
                o.append(f'<path d="M{x:.1f} {y1 + h:.1f} V{y1 + r:.1f} Q{x:.1f} {y1:.1f} {x + r:.1f} {y1:.1f} H{x + w - r:.1f} Q{x + w:.1f} {y1:.1f} {x + w:.1f} {y1 + r:.1f} V{y1 + h:.1f} Z" fill="{t["c"][j]}"><title>{title}</title></path>')
            else:
                o.append(f'<rect x="{x:.1f}" y="{y1:.1f}" width="{w:.1f}" height="{h:.1f}" fill="{t["c"][j]}"><title>{title}</title></rect>')
            base += v
    o.append(f'<line x1="{L}" x2="{W - R}" y1="{y(0):.1f}" y2="{y(0):.1f}" stroke="{t["text2"]}" stroke-width="1"/>')
    for us in range(0, MAX_US + 1, 25):
        xx = L + us / BIN_US * bw
        o.append(f'<text x="{xx:.1f}" y="{T + ph + 18}" font-size="11" text-anchor="middle" fill="{t["text2"]}">{us}</text>')
    o.append(f'<text x="{L + pw / 2}" y="{H - 14}" font-size="11.5" text-anchor="middle" fill="{t["text2"]}">microseconds after the switch</text>')
    o.append("</svg>")
    return "\n".join(o)

if __name__ == "__main__":
    counts, runs, switches = load()
    with open(os.path.join(HERE, "freq-switch.csv"), "w", newline="") as f:
        w = csv.writer(f); w.writerow(["from_us", "to_us"] + [c for c, _ in CAUSES])
        for i, c in enumerate(counts): w.writerow([i * BIN_US, (i + 1) * BIN_US] + c)
    for name, t in THEMES.items():
        open(os.path.join(HERE, f"freq-switch-{name}.svg"), "w").write(svg(counts, runs, switches, t))
    print(f"{runs} runs, {switches} switches; peak bin {max(sum(c) for c in counts)}")
