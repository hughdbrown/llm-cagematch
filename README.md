# llm-cagematch

Give two or more LLM agents the same task and let another LLM judge the results.

llm-cagematch is a terminal app. You pick the models, write the task, and watch them work in parallel. The judge then reads every entry without being told which model made it, scores each one, and names a winner.

> **Warning:** agents run without permission prompts. Competitors and the judge can edit files and run commands as you. Each one starts in its own temporary directory, but that is not a sandbox. Only run tasks and models you trust.

## Requirements

- macOS or another Unix, and a recent stable Rust toolchain
- The command-line program for each kind of model you use:

| Program | Needed for |
|---|---|
| `claude` | Claude subscription (the default judge) |
| `codex` | ChatGPT subscription |
| `agy` | Google subscription (Antigravity) |
| `opencode` v2 | Everything else: local and network servers, API keys |

Log in to each program before you start. [`just`](https://github.com/casey/just) is optional; it runs the recipes below.

## Quick start

From the source folder:

```sh
just run examples/binary-search-prompt.md
```

Without `just`:

```sh
cp cagematch.example.toml cagematch.toml
cargo run -- examples/binary-search-prompt.md
```

Then:

1. Move with `↑` `↓` and press `Space` on at least two models.
2. Press `Tab` to edit the task, and `Tab` again to go back.
3. To change the judge, press `Enter` on a model. This lasts until you quit.
4. Press `Ctrl+R` to start.

The bundled `llms.json` lists its author's servers and models. Edit it to match yours.

## How a match works

1. **Check.** Every model, including the judge, must answer "Tell me the capital of France". If its server URL is known, the app first pings a remote host and tries the port. If any check fails, the match does not start.
2. **Compete.** Competitors run in parallel, each in a new temporary directory. Each has a time limit, 300 seconds by default.
3. **Judge.** Entries are moved to `entry-1`, `entry-2` and so on. The judge sees those labels, not model names, and has no time limit.

A competitor that runs out of time is not disqualified: its partial work is judged. If every competitor exits with an error, no winner is named.

## Keys

Press `q` to quit from a list, or to close the full output. `Ctrl+C` quits immediately from anywhere, and stops a running match.

| Setup screen | |
|---|---|
| `Space` | Pick or unpick a model |
| `Enter` | Make this model the judge; on the chosen judge, go back to the configured one |
| `Tab` | Switch between models and prompt |
| `u` | Turn UI skills on or off |
| `Ctrl+R` | Start the match |

| Match screen | |
|---|---|
| `Space`, `←` `→` | Expand or collapse a model's output |
| `a` | Expand or collapse all |
| `Enter` | Show the full output; on the judge's row, the verdict |
| `s` | Save the results (after the match) |
| `Esc` | Return to setup (after the match) |
| `q` | Quit; asks first if a match is running |

`Shift+↑` and `Shift+↓` jump to the first and last item.

## Configuration

The app reads two files from the current directory. Use `--config` and `--llms` to point to others.

### `llms.json`: the models

This is an [opencode](https://opencode.ai) v2 config file. Comments are allowed. Every model in it appears in the app as `provider/model`.

```jsonc
{
  "providers": {
    // Subscription: runs the vendor's own program on your login.
    "claude": {
      "package": "claude-cli",
      "models": { "opus": {}, "haiku": {} }
    },
    // API key, read from the named environment variable.
    "anthropic": {
      "env": ["ANTHROPIC_API_KEY"],
      "models": { "claude-haiku-5-5": {} }
    },
    // A server on this machine or your network.
    "ollama-local": {
      "package": "aisdk:@ai-sdk/openai-compatible",
      "settings": { "baseURL": "http://127.0.0.1:11434/v1" },
      "models": { "qwen3.5:4b": {} }
    }
  }
}
```

The subscription packages are `claude-cli`, `codex-cli` and `agy-cli`. They are specific to llm-cagematch. For these models the app hides variables such as `ANTHROPIC_API_KEY` from the program, so it uses your subscription even when a key is set.

### `cagematch.toml`: the judge and extra competitors

```toml
# Skills competitors are told to use when UI skills are on.
ui_skills = ["hallmark"]

# A model from llms.json, or any name plus a `command`.
[judge]
name = "claude/opus"

# Optional: a competitor with its own command or time limit.
[[competitors]]
name = "claude-plan"
command = ["claude", "-p", "--permission-mode", "acceptEdits", "--model", "opus"]
timeout_secs = 600
```

A `command` is a list of arguments, not a shell line. The prompt arrives on stdin. These commands see your environment unchanged, so `claude` here uses `ANTHROPIC_API_KEY` if it is set.

## Command line

```
llm-cagematch [OPTIONS] [PROMPT_FILE]

  -c, --config <CONFIG>  Judge and extra competitors [default: cagematch.toml]
  -l, --llms <LLMS>      Model list [default: llms.json]
  -o, --out <OUT>        Output directory [default: cagematch-runs/<unix-time>]
      --ui               Start with UI skills on
```

## Results

Each match writes to `cagematch-runs/<unix-time>/`:

```
task.md       the task
arena/        each model's files, in entry-1, entry-2, ...
logs/         output of each check and each competitor
verdict.md    the judge's output
```

Press `s` after a match to save a copy with folders named by model, plus a `results.md` that maps entries to models. The default location is `results/<task>`.

## Known limits

- Agents may load your global settings, hooks and plugins, which can affect both entries and verdicts.
- Judges have been seen to break ties in favour of the first entry.
- There is no mode without the terminal UI.

## Development

```sh
just test      # run the tests
just lint      # check formatting and clippy
just deploy    # lint, test, then install to ~/.cargo/bin
```

The installed program still looks for its config files in the current directory.
