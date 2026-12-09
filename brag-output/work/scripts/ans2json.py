"""Convert tmux `capture-pane -e` captures into frames.js (HTML frames with timings) for the video pages."""
import html, json, re, sys
from pathlib import Path

caps = Path(sys.argv[1]); out = Path(sys.argv[2])
# Terminal palette (dark theme) for the 16 base colours.
BASE = ["#1b1f27", "#ff6b6b", "#5fd38d", "#f5c451", "#6aa8ff", "#d68cff", "#22d3ee", "#d8dee9",
        "#5c6370", "#ff8585", "#7ee2a8", "#ffd876", "#8fbfff", "#e3a8ff", "#67e8f9", "#ffffff"]
FG, BG = "#d8dee9", "#0d1117"

def c256(n):
    if n < 16: return BASE[n]
    if n < 232:
        n -= 16; v = [0, 95, 135, 175, 215, 255]
        return "#%02x%02x%02x" % (v[n // 36], v[n // 6 % 6], v[n % 6])
    g = 8 + (n - 232) * 10; return "#%02x%02x%02x" % (g, g, g)

def convert(text):
    lines = []
    for raw in text.split("\n")[:26]:
        st = dict(fg=None, bg=None, bold=False, dim=False, rev=False)
        out_spans = []; buf = ""
        def flush():
            nonlocal buf
            if not buf: return
            fg, bg = st["fg"] or FG, st["bg"]
            if st["rev"]: fg, bg = (bg or BG), (st["fg"] or FG)
            css = [f"color:{fg}"]
            if bg: css.append(f"background:{bg}")
            if st["bold"]: css.append("font-weight:700")
            if st["dim"]: css.append("opacity:.55")
            out_spans.append(f'<span style="{";".join(css)}">{html.escape(buf)}</span>'); buf = ""
        i = 0
        for m in re.finditer(r"\x1b\[([0-9;]*)m", raw):
            buf += raw[i:m.start()]; i = m.end(); flush()
            codes = [int(c) if c else 0 for c in m.group(1).split(";")]
            k = 0
            while k < len(codes):
                c = codes[k]
                if c == 0: st.update(fg=None, bg=None, bold=False, dim=False, rev=False)
                elif c == 1: st["bold"] = True
                elif c == 2: st["dim"] = True
                elif c == 22: st["bold"] = st["dim"] = False
                elif c == 7: st["rev"] = True
                elif c == 27: st["rev"] = False
                elif 30 <= c <= 37: st["fg"] = BASE[c - 30]
                elif 90 <= c <= 97: st["fg"] = BASE[c - 82]
                elif c == 39: st["fg"] = None
                elif 40 <= c <= 47: st["bg"] = BASE[c - 40]
                elif 100 <= c <= 107: st["bg"] = BASE[c - 92]
                elif c == 49: st["bg"] = None
                elif c in (38, 48) and k + 2 < len(codes) and codes[k + 1] == 5:
                    st["fg" if c == 38 else "bg"] = c256(codes[k + 2]); k += 2
                elif c in (38, 48) and k + 4 < len(codes) and codes[k + 1] == 2:
                    st["fg" if c == 38 else "bg"] = "#%02x%02x%02x" % tuple(codes[k + 2:k + 5]); k += 4
                k += 1
        buf += raw[i:]; flush()
        lines.append("".join(out_spans) or " ")
    return "\n".join(lines)

index = [l.split() for l in (caps / "index.txt").read_text().splitlines()]
t0 = float(index[0][0])
frames = [{"t": round(float(t) - t0, 2), "name": n, "html": convert((caps / n).read_text(errors="replace"))}
          for t, n in index]
for f in frames:  # agents' macOS temp dirs are machine-specific; show them as /tmp/
    f["html"] = re.sub(r"/private/var/folders/[^ <]*?/T/", "/tmp/", f["html"])
assert not any("var/folders" in f["html"] for f in frames)
out.write_text("window.FRAMES=" + json.dumps(frames) + ";")
print(len(frames), "frames,", frames[-1]["t"], "s")
