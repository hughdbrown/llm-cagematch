# Brag plan: Progress Report

**What it is:** llm-cagematch, where several LLMs compete on one prompt and a judge LLM blindly picks the winner.
**Who it's for:** the people following the build, as a progress update.
**What sets it apart:** it went from a plain CLI (v0.1.0) to a live TUI (v0.5.0) in one day, over six versions.
**Best claim:** "One day. Six versions." It's true: 0.1.0, 0.2.0, 0.3.0, 0.3.1, 0.4.0 and 0.5.0 were all committed on 2026-12-08.
**Visual hook:** a version counter rolling from v0.1.0 to v0.5.0.
**Real UI:** the v0.4 CLI output from the live fizzbuzz run, the llms.json structure, and the real v0.5 TUI recording.
**Tone:** polished, app-store style feature cards.
**Share caption:** Day one of llm-cagematch: six versions, from a CLI to a live TUI where local models race and a blind judge picks the winner. Claude and Codex enter the ring next.

## Storyboard: 120 BPM, beat = 0.5s. Total 20.0s.
| # | Time | Scene | On screen | Sound |
|---|------|-------|-----------|-------|
| 1 | 0.0–2.5 | Hook | "One day. Six versions." over a version counter rolling v0.1.0 → v0.5.0 | Soft kick enters, bell on each version tick |
| 2 | 2.5–5.5 | v0.1 | Card: "Models compete. A blind judge picks." The CLI output types in: entries, then "Winner: …". | Pluck arpeggio |
| 3 | 5.5–9.0 | v0.2–0.3 | Card: "Parallel runs. Time limits. Partial work still scored." Three bars race in parallel; one hits its limit and turns magenta: "timed out · still judged". | Groove, soft whoosh in |
| 4 | 9.0–12.0 | v0.4 | Card: "Bring your own LLM servers." An llms.json snippet in opencode format. | Groove |
| 5 | 12.0–16.5 | v0.5 | Card: "Now it's a live TUI." The real TUI montage: picking → running → winner line. | Lift, brighter chords |
| 6 | 16.5–20.0 | Outro | "20 tests passing · live-tested on local models", then "Next: Claude & Codex enter the ring." over the wordmark and v0.5.0 | Resolve on C |

## Notes
- The racing bars in scene 3 are an illustration of the behaviour, drawn in the TUI's colours and statuses; they are not a capture.
- In the llms.json snippet, the baseURL host is shown as a fictional `studio.local`, and the real IPs are not shown.
- The terminal frames are real captures with the temp paths shown as `/tmp/`.
