"""Tiny stdlib synth: renders the two brag soundtracks to 16-bit WAV on one 120 BPM grid."""
import math, random, struct, sys, wave

SR = 44100
BEAT = 0.5          # 120 BPM
random.seed(7)

def note(n):        # MIDI note number -> Hz
    return 440.0 * 2 ** ((n - 69) / 12)

class Mix:
    def __init__(self, seconds):
        self.buf = [0.0] * int(seconds * SR)
    def add(self, t0, samples, gain=1.0):
        i0 = int(round(t0 * SR))
        buf = self.buf
        for k, v in enumerate(samples):
            i = i0 + k
            if 0 <= i < len(buf):
                buf[i] += v * gain
    def write(self, path, fade_out=0.6, drive=1.3):
        n = len(self.buf); fo = int(fade_out * SR)
        out = []
        for i, v in enumerate(self.buf):
            if i > n - fo:
                v *= (n - i) / fo
            out.append(math.tanh(v * drive))
        peak = max(abs(v) for v in out) or 1
        scale = 0.89 / peak  # about -1 dBFS
        with wave.open(path, 'wb') as w:
            w.setnchannels(1); w.setsampwidth(2); w.setframerate(SR)
            w.writeframes(b''.join(struct.pack('<h', int(v * scale * 32767)) for v in out))

def env_exp(n, decay):
    return [math.exp(-i / (decay * SR)) for i in range(n)]

def kick(punch=1.0):
    n = int(0.42 * SR); out = []; ph = 0.0
    for i in range(n):
        t = i / SR
        f = 45 + 110 * math.exp(-t * 28)
        ph += 2 * math.pi * f / SR
        out.append(math.sin(ph) * math.exp(-t * 7.5) * punch + (0.25 * math.exp(-t * 300) if i < 200 else 0))
    return out

def noise_hp(n, decay, hp=0.85):
    out = []; prev_in = prev_out = 0.0
    for i in range(n):
        x = random.uniform(-1, 1)
        y = hp * (prev_out + x - prev_in); prev_in, prev_out = x, y
        out.append(y * math.exp(-i / (decay * SR)))
    return out

def noise_lp(n, decay, lp=0.08):
    out = []; y = 0.0
    for i in range(n):
        y += lp * (random.uniform(-1, 1) - y)
        out.append(y * math.exp(-i / (decay * SR)))
    return out

def snare():
    n = int(0.25 * SR)
    body = [math.sin(2 * math.pi * 185 * i / SR) * math.exp(-i / (0.06 * SR)) for i in range(n)]
    return [b * 0.5 + s * 0.8 for b, s in zip(body, noise_hp(n, 0.12, 0.6))]

def clap():
    n = int(0.2 * SR); base = noise_hp(n, 0.07, 0.75)
    return [v * (1.0 if (i > 0.012 * SR or i % 400 < 220) else 0.3) for i, v in enumerate(base)]

def hat(decay=0.035):
    return noise_hp(int(0.12 * SR), decay, 0.95)

def tone(freq, dur, harmonics=(1.0,), attack=0.005, decay=None, release=0.05, detune=0.0):
    n = int(dur * SR); out = []
    for i in range(n):
        t = i / SR
        v = 0.0
        for h, a in enumerate(harmonics, start=1):
            v += a * math.sin(2 * math.pi * freq * h * t)
            if detune:
                v += a * 0.6 * math.sin(2 * math.pi * freq * (1 + detune) * h * t)
        e = min(1.0, t / attack) if attack else 1.0
        if decay:
            e *= math.exp(-t / decay)
        if t > dur - release:
            e *= max(0.0, (dur - t) / release)
        out.append(v * e)
    return out

SAW = tuple(1 / h for h in range(1, 9))
WARM = (1.0, 0.35, 0.15, 0.06)

def impact(root_hz=55.0):
    n = int(1.6 * SR); out = []; ph = 0.0; lp = 0.0
    for i in range(n):
        t = i / SR
        f = root_hz * (1.6 * math.exp(-t * 6) + 0.55)
        ph += 2 * math.pi * f / SR
        lp += 0.05 * (random.uniform(-1, 1) - lp)
        out.append(math.sin(ph) * math.exp(-t * 2.2) + lp * 2.2 * math.exp(-t * 5))
    return out

def riser(dur):
    n = int(dur * SR); out = []; y = 0.0
    for i in range(n):
        x = i / n
        a = 0.02 + 0.6 * x * x          # filter opens as it rises
        y += a * (random.uniform(-1, 1) - y)
        out.append(y * (x ** 2) * 1.4)
    return out

def whoosh(dur=0.45):
    n = int(dur * SR); out = []; y = 0.0
    for i in range(n):
        x = i / n
        y += 0.06 * (random.uniform(-1, 1) - y)
        out.append(y * math.sin(math.pi * x) ** 2 * 2.5)
    return out

def bell(freq, dur=0.9):
    return tone(freq, dur, harmonics=(1.0, 0.0, 0.25, 0.0, 0.08), attack=0.002, decay=0.28, release=0.1)

def fight_night(path):
    m = Mix(21.0)
    A1, F1, G1 = note(33), note(29), note(31)
    # Hook: three slams with a low drone underneath.
    for t in (0.0, 1.0, 2.0):
        m.add(t, impact(55.0), 0.55); m.add(t, kick(1.2), 0.9)
        m.add(t, tone(note(57), 0.9, SAW, attack=0.003, decay=0.25), 0.16)   # A3 stab
        m.add(t, tone(note(60), 0.9, SAW, attack=0.003, decay=0.25), 0.12)   # C4
        m.add(t, tone(note(64), 0.9, SAW, attack=0.003, decay=0.25), 0.12)   # E4
    m.add(0.0, tone(A1, 3.0, WARM, attack=0.3, release=0.3), 0.22)
    m.add(2.0, riser(1.0), 0.18)
    # Groove 3.0–17.0: Am | Am | F | G per two-second bar.
    roots = [A1, A1, F1, G1]
    t = 3.0; beat = 0
    while t < 17.0 - 1e-9:
        bar = int((t - 3.0) // 2.0); root = roots[bar % 4]
        m.add(t, kick(), 0.85)
        if beat % 2 == 1:
            m.add(t, snare(), 0.32)
        for k in (0, 1):                      # bass in eighths
            m.add(t + k * 0.25, tone(root, 0.22, WARM, attack=0.004, release=0.04), 0.32)
            m.add(t + k * 0.25, tone(root * 2, 0.2, SAW[:4], attack=0.004, decay=0.08), 0.05)
        if t >= 6.5:                           # hats once the fight starts
            m.add(t + 0.25, hat(), 0.1); m.add(t, hat(0.02), 0.05)
        t += BEAT; beat += 1
    for t in (3.0, 6.5, 10.0, 13.5):           # chord stabs on scene cuts
        for n, g in ((57, .14), (60, .1), (64, .1), (69, .07)):
            m.add(t, tone(note(n), 0.6, SAW, attack=0.003, decay=0.18), g)
    m.add(6.5, impact(55.0), 0.45)
    m.add(15.5, riser(1.5), 0.2)
    t = 16.0
    while t < 17.0 - 1e-9:                      # snare roll into the belt
        m.add(t, snare(), 0.1 + 0.22 * (t - 16.0)); t += 0.125
    # Belt 17.0–21.0: final impact, A minor chord rings out, bells for the wordmark.
    m.add(17.0, impact(55.0), 0.7); m.add(17.0, kick(1.3), 0.9)
    for n, g in ((45, .2), (57, .12), (60, .1), (64, .1), (69, .08)):
        m.add(17.0, tone(note(n), 4.0, SAW[:5], attack=0.004, decay=1.6, release=0.4, detune=0.004), g)
    m.add(19.0, bell(note(81)), 0.16); m.add(19.5, bell(note(76)), 0.14); m.add(20.0, bell(note(81)), 0.12)
    m.write(path)

def progress(path):
    m = Mix(20.0)
    C, Am, F, G = [48, 52, 55, 60], [45, 48, 52, 57], [41, 45, 48, 53], [43, 47, 50, 55]
    bars = [C, Am, F, G, C, Am, F, G, F, C]
    for b, chord in enumerate(bars):            # soft pad, one chord per 2s bar
        t0 = b * 2.0
        for n in chord[1:]:
            m.add(t0, tone(note(n + 12), 2.05, WARM, attack=0.25, release=0.3, detune=0.003), 0.045)
        if t0 >= 2.0:                            # bass from the first card
            for k in range(4):
                m.add(t0 + k * BEAT, tone(note(chord[0] - 12), 0.42, WARM, attack=0.01, release=0.08), 0.28)
        bright = 0.05 if t0 >= 12.0 else 0.035   # arpeggio lifts for the TUI scene
        for k in range(8):                        # plucked arpeggio in eighths
            n = chord[k % 4] + (24 if k % 8 >= 4 else 12)
            m.add(t0 + k * 0.25, tone(note(n), 0.3, (1.0, 0.3, 0.1), attack=0.002, decay=0.09), bright)
    for i, n in enumerate((72, 74, 76, 79, 81, 84)):  # version counter ticks
        m.add(0.5 + i * 0.25, bell(note(n)), 0.13)
    t = 2.5; beat = 0
    while t < 18.0 - 1e-9:                        # light groove
        m.add(t, kick(0.8), 0.55)
        if beat % 2 == 1:
            m.add(t, clap(), 0.16)
        m.add(t + 0.25, hat(0.02), 0.06)
        t += BEAT; beat += 1
    for t, n in ((2.5, 76), (5.5, 79), (9.0, 76), (12.0, 84), (16.5, 79)):  # card changes
        m.add(t - 0.45, whoosh(), 0.12); m.add(t, bell(note(n)), 0.14)
    m.add(18.0, kick(0.9), 0.6)
    for n in (60, 64, 67, 72):                    # resolve on C
        m.add(18.0, tone(note(n), 2.0, WARM, attack=0.01, decay=1.2, release=0.3), 0.08)
    m.write(path, fade_out=0.8)

if __name__ == '__main__':
    which, out = sys.argv[1], sys.argv[2]
    {'fight-night': fight_night, 'progress': progress}[which](out)
    print('wrote', out)
