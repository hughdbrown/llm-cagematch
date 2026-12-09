# Brag plan: Fight Night

**What it is:** a terminal app that has several LLMs build the same thing in separate folders, then has a judge LLM score the work without seeing the model names and pick a winner.
**Who it's for:** developers choosing between local and hosted models for agent work.
**What sets it apart:** the models race in parallel against a time limit, you watch every one of them work live in a TUI, and the judge never learns which model wrote which entry.
**Best claim:** a real match. qwen4 finished in 26s, scored 9/10 from the judge and won.
**Visual hook:** a cage-match poster: "THREE MODELS. ONE PROMPT. ONE JUDGE."
**Real UI:** a real recording of llm-cagematch v0.5.0 (tmux, with colour). It shows picking models, the running accordion with live output, the judge overlay and the winner line.
**Tone:** cinematic with a wrestling fight-night feel; the name "cagematch" asks for it.
**Share caption:** Three local models, one prompt, one judge who doesn't know who's who. qwen4 took the belt in 26 seconds.

## Angle
Present one real match as a fight night, in rounds: pick the fighters, fight, watch, judge, belt.

## Storyboard: 120 BPM, beat = 0.5s, every cut on a beat. Total 21.0s.
| # | Time | Scene | On screen | Sound |
|---|------|-------|-----------|-------|
| 1 | 0.0–3.0 | Hook | Cage mesh with a spotlight. "THREE MODELS." slams in at 0.0, "ONE PROMPT." at 1.0, "ONE JUDGE." at 2.0. | Impact on each slam, low A drone |
| 2 | 3.0–6.5 | Round 1 · Pick | A terminal window flies in. The real setup screen picks 3 models. Caption: "Pick your fighters." | Drums enter, bass on A |
| 3 | 6.5–10.0 | Round 2 · Fight | The ⌃R keycap is pressed and the screen cuts to "running Ns / 300s" for all three. Caption: "All three fight at once." Chip: "300s on the clock". | Impact on ⌃R, full groove |
| 4 | 10.0–13.5 | Round 3 · Watch | Zoom on the expanded accordion: qwen4's live output prints the primes, and the rows flip to completed 20s and 26s. Caption: "Watch every model work, live." | Groove, hats |
| 5 | 13.5–17.0 | Round 4 · Judge | The judge overlay, zoomed: "entry-3 — 9/10 … WINNER: entry-3". Caption: "A blind judge scores the code." | Snare roll into a riser |
| 6 | 17.0–21.0 | Belt | Gold card: "WINNER / qwen4:35b-a3b / finished in 26s · scored 9/10". At 19.0 the wordmark "llm-cagematch" appears with "May the best model win." | Big impact, final A chord ringing out |

## Visual identity
- The TUI's own palette: cyan focus borders, green for completed, yellow for running.
- Gold (#f5c451) for the belt, on a near-black (#07080b) chain-link mesh.
- Type: SF Pro heavy for the display text, Menlo for the terminal.

## Source and redactions
- The terminal frames are real tmux captures from a live run on 2026-12-08, using `--llms demo-llms.json`, a 7-model subset of the real llms.json.
- Agent temp paths (`/private/var/folders/…/T/`) are shown as `/tmp/`.
- No server IPs, names or emails appear.
