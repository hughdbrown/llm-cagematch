//! Pit several LLM command-line agents against each other on one task and let a
//! judge LLM pick the winner.
//!
//! Competitors run in parallel, each in its own fresh temporary directory so it
//! cannot see the other entries, and each under its own time limit. Every entry,
//! finished, failed or cut off at the limit, is moved into `<out>/arena/entry-N`
//! and judged as it stands. The judge runs inside `<out>/arena` with no time
//! limit and only sees anonymous entry labels, never model names.
//!
//! LLM servers are described in a separate JSON file in opencode's config
//! format. Agents run with `opencode` get it as `opencode.json` in their
//! working directory while they run.

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs::{self, File};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

/// Placeholder in a command's arguments that is replaced by the prompt text.
pub const PROMPT_PLACEHOLDER: &str = "{prompt}";

/// File name opencode reads as project config from its working directory.
const OPENCODE_CONFIG_FILE: &str = "opencode.json";

/// A competing LLM agent.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Competitor {
    pub name: String,
    /// Program and arguments; one argument must contain `{prompt}`.
    pub command: Vec<String>,
    /// Seconds the competitor may work before it is stopped and its partial work judged.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_timeout_secs() -> u64 {
    300
}

impl Competitor {
    /// A competitor that runs `model` (`provider/model` from the LLM config) in opencode.
    pub fn opencode(model: &str) -> Self {
        let command = [
            "opencode",
            "run",
            "--auto",
            "--model",
            model,
            PROMPT_PLACEHOLDER,
        ];
        Self {
            name: model.to_owned(),
            command: command.map(str::to_owned).to_vec(),
            timeout_secs: default_timeout_secs(),
        }
    }
}

/// The judging LLM agent. It has no time limit.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Judge {
    pub name: String,
    /// Program and arguments; one argument must contain `{prompt}`.
    pub command: Vec<String>,
}

/// Contents of the TOML config file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Competitors beyond the models in the LLM config, such as claude or codex.
    #[serde(default)]
    pub competitors: Vec<Competitor>,
    pub judge: Judge,
    /// Skills competitors are told to use on UI tasks.
    #[serde(default = "default_ui_skills")]
    pub ui_skills: Vec<String>,
}

fn default_ui_skills() -> Vec<String> {
    vec!["hallmark".to_owned()]
}

fn check_agent(name: &str, command: &[String]) -> Result<()> {
    ensure!(!name.trim().is_empty(), "agent name must not be empty");
    ensure!(!command.is_empty(), "agent '{name}' has an empty command");
    ensure!(
        command.iter().any(|a| a.contains(PROMPT_PLACEHOLDER)),
        "agent '{name}' command has no {PROMPT_PLACEHOLDER} argument"
    );
    Ok(())
}

impl Config {
    /// Read and validate a config file.
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("invalid config {}", path.display()))
    }

    /// Parse and validate config text.
    pub fn parse(text: &str) -> Result<Self> {
        let config: Config = toml::from_str(text)?;
        check_agent(&config.judge.name, &config.judge.command)?;
        let mut names = HashSet::new();
        for c in &config.competitors {
            check_agent(&c.name, &c.command)?;
            ensure!(
                c.timeout_secs > 0,
                "competitor '{}' timeout_secs must be positive",
                c.name
            );
            ensure!(
                names.insert(c.name.as_str()),
                "duplicate competitor name '{}'",
                c.name
            );
        }
        Ok(config)
    }

    /// Every selectable competitor: the config's own, then each LLM config model
    /// the config does not already name.
    pub fn pool(&self, llms: &LlmConfig) -> Vec<Competitor> {
        let mut pool = self.competitors.clone();
        for model in &llms.models {
            if !pool.iter().any(|c| &c.name == model) {
                pool.push(Competitor::opencode(model));
            }
        }
        pool
    }
}

/// The LLM server config: an opencode config file in JSON.
#[derive(Debug, Clone)]
pub struct LlmConfig {
    /// The file as read; written verbatim as each opencode agent's project config.
    pub text: String,
    /// Every `provider/model` it defines.
    pub models: Vec<String>,
}

impl LlmConfig {
    /// Read and validate an LLM config file.
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading LLM config {}", path.display()))?;
        Self::parse(text).with_context(|| format!("invalid LLM config {}", path.display()))
    }

    /// Parse and validate LLM config text.
    pub fn parse(text: String) -> Result<Self> {
        let json: serde_json::Value = serde_json::from_str(&text).context("not valid JSON")?;
        let Some(providers) = json.get("providers").and_then(|p| p.as_object()) else {
            bail!("no \"providers\" object");
        };
        let models = providers
            .iter()
            .flat_map(|(provider, p)| {
                p.get("models")
                    .and_then(|m| m.as_object())
                    .into_iter()
                    .flat_map(|m| m.keys())
                    .map(move |model| format!("{provider}/{model}"))
            })
            .collect();
        Ok(Self { text, models })
    }
}

/// How an agent's run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    /// Exited with status 0.
    Completed,
    /// Could not start, or exited non-zero.
    Failed,
    /// Stopped at its time limit.
    TimedOut,
    /// Stopped because the match was cancelled.
    Cancelled,
}

/// Progress of a running match.
#[derive(Debug)]
pub enum Event {
    /// Competitor `index` started; its output goes to `log`.
    Started { index: usize, log: PathBuf },
    /// Competitor `index` stopped.
    Finished { index: usize, finish: Finish },
    /// The judge started; its verdict goes to `log`.
    Judging { log: PathBuf },
}

/// One competitor's entry. Every entry is judged, however its run ended.
#[derive(Debug)]
pub struct Entry {
    pub label: String,
    pub name: String,
    pub finish: Finish,
}

/// Result of a whole match.
#[derive(Debug)]
pub struct Outcome {
    pub entries: Vec<Entry>,
    /// Name of the competitor the judge picked, if its verdict named one.
    pub winner: Option<String>,
    pub verdict_path: PathBuf,
}

/// Text sent to every competitor.
pub fn competitor_prompt(task: &str, skills: &[String], timeout_secs: u64) -> String {
    let mut prompt = format!(
        "{task}\n\n---\nWork only inside the current directory. Write every file you \
         produce there. Your result will be judged against other entries, so deliver \
         your best, complete work. You have {timeout_secs} seconds; when time runs out \
         you are stopped and whatever is in the directory is judged.\n"
    );
    if !skills.is_empty() {
        prompt.push_str(&format!("Use these skills: {}.\n", skills.join(", ")));
    }
    prompt
}

/// Text sent to the judge.
pub fn judge_prompt(task: &str, labels: &[&str]) -> String {
    format!(
        "You are judging a competition. Each entry below is a directory in the \
         current directory, produced independently for the same task.\n\n\
         # Task\n{task}\n\n# Entries\n{}\n\n\
         Inspect every entry's files (run or build them if that helps). Score each \
         entry from 1 to 10 for correctness, completeness and quality, with a short \
         justification. Then end your answer with exactly one line of the form\n\
         WINNER: <entry-label>\n",
        labels
            .iter()
            .map(|l| format!("- {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// The entry label on the judge's last `WINNER:` line, if any.
pub fn parse_winner(verdict: &str) -> Option<&str> {
    verdict
        .lines()
        .rev()
        .find_map(|line| line.trim().trim_matches('*').trim().strip_prefix("WINNER:"))
        .map(|rest| {
            rest.trim()
                .trim_matches(|c: char| !c.is_alphanumeric() && c != '-')
        })
        .filter(|label| !label.is_empty())
}

/// One match: who competes, on what, and where the results go.
#[derive(Debug)]
pub struct Match {
    pub competitors: Vec<Competitor>,
    pub judge: Judge,
    /// LLM config text, given to opencode agents.
    pub llms: String,
    pub task: String,
    /// Skills competitors are told to use.
    pub skills: Vec<String>,
    /// Output directory.
    pub out: PathBuf,
    /// Progress reports; sending to a closed channel is ignored.
    pub events: Sender<Event>,
    /// Set to stop every running agent and end the match.
    pub cancel: Arc<AtomicBool>,
}

impl Match {
    /// Run all competitors in parallel, then the judge. All output goes under `out`.
    pub fn run(&self) -> Result<Outcome> {
        ensure!(
            self.competitors.len() >= 2,
            "need at least two competitors, found {}",
            self.competitors.len()
        );
        let arena = self.out.join("arena");
        let logs = self.out.join("logs");
        for dir in [&arena, &logs] {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        fs::write(self.out.join("task.md"), &self.task).context("writing task.md")?;

        let entries = thread::scope(|scope| {
            let (arena, logs) = (&arena, &logs);
            let handles: Vec<_> = (0..self.competitors.len())
                .map(|index| scope.spawn(move || self.compete(index, arena, logs)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("competitor thread panicked"))
                .collect::<Result<Vec<Entry>>>()
        })?;
        ensure!(!self.cancel.load(Ordering::Relaxed), "match cancelled");

        let labels: Vec<&str> = entries.iter().map(|e| e.label.as_str()).collect();
        let verdict_path = self.out.join("verdict.md");
        let _ = self.events.send(Event::Judging {
            log: verdict_path.clone(),
        });
        let judged = self.run_agent(
            &self.judge.name,
            &self.judge.command,
            &judge_prompt(&self.task, &labels),
            &arena,
            &verdict_path,
            None,
        )?;
        match judged {
            Finish::Completed => {}
            Finish::Cancelled => bail!("match cancelled"),
            _ => bail!(
                "judge '{}' failed; see {}",
                self.judge.name,
                verdict_path.display()
            ),
        }
        let verdict = fs::read_to_string(&verdict_path).context("reading verdict")?;
        let winner = parse_winner(&verdict).and_then(|label| {
            entries
                .iter()
                .find(|e| e.label == label)
                .map(|e| e.name.clone())
        });
        Ok(Outcome {
            entries,
            winner,
            verdict_path,
        })
    }

    /// Run competitor `index` in a fresh work dir, then move that dir to `arena/entry-N`.
    fn compete(&self, index: usize, arena: &Path, logs: &Path) -> Result<Entry> {
        let agent = &self.competitors[index];
        let label = format!("entry-{}", index + 1);
        // Fresh dir outside `out`, so this competitor cannot find the other entries.
        let work = tempfile::Builder::new()
            .prefix("cagematch-")
            .tempdir()
            .context("creating work directory")?;
        let log = logs.join(format!("{label}.log"));
        let _ = self.events.send(Event::Started {
            index,
            log: log.clone(),
        });
        let prompt = competitor_prompt(&self.task, &self.skills, agent.timeout_secs);
        let limit = Duration::from_secs(agent.timeout_secs);
        let finish = self
            .run_agent(
                &agent.name,
                &agent.command,
                &prompt,
                work.path(),
                &log,
                Some(limit),
            )
            .unwrap_or_else(|e| {
                // The log is where the user looks; record why the agent never ran.
                let _ = fs::write(&log, format!("{e:#}\n"));
                Finish::Failed
            });
        let _ = self.events.send(Event::Finished { index, finish });
        let work = work.keep();
        let dest = arena.join(&label);
        // shortcut: rename fails across filesystems; copy recursively if temp and out ever differ.
        fs::rename(&work, &dest).with_context(|| {
            format!(
                "moving {} to {} (work left in place)",
                work.display(),
                dest.display()
            )
        })?;
        Ok(Entry {
            label,
            name: agent.name.clone(),
            finish,
        })
    }

    /// Run `command` in `dir`, sending stdout and stderr to `log`. Stops at `limit`,
    /// if given, or on cancel. Whatever the agent left running in its process group
    /// is killed. An `opencode` agent gets the LLM config as its project config.
    fn run_agent(
        &self,
        name: &str,
        command: &[String],
        prompt: &str,
        dir: &Path,
        log: &Path,
        limit: Option<Duration>,
    ) -> Result<Finish> {
        let args: Vec<String> = command
            .iter()
            .map(|a| a.replace(PROMPT_PLACEHOLDER, prompt))
            .collect();
        let llm_config = (Path::new(&args[0]).file_name() == Some("opencode".as_ref()))
            .then(|| dir.join(OPENCODE_CONFIG_FILE));
        if let Some(path) = &llm_config {
            fs::write(path, &self.llms).with_context(|| format!("writing {}", path.display()))?;
        }
        let out = File::create(log).with_context(|| format!("creating log {}", log.display()))?;
        let err = out.try_clone().context("duplicating log handle")?;
        let mut child = Command::new(&args[0])
            .args(&args[1..])
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            // Own process group, so background jobs the agent starts can be killed with it.
            .process_group(0)
            .spawn()
            .with_context(|| format!("starting '{name}' ({})", args[0]))?;
        let deadline = limit.map(|limit| Instant::now() + limit);
        let finish = loop {
            if let Some(status) = child.try_wait().context("waiting for agent")? {
                break if status.success() {
                    Finish::Completed
                } else {
                    Finish::Failed
                };
            }
            if self.cancel.load(Ordering::Relaxed) {
                break Finish::Cancelled;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                break Finish::TimedOut;
            }
            thread::sleep(Duration::from_millis(100));
        };
        let pgid = libc::pid_t::try_from(child.id()).context("pid out of range")?;
        // SAFETY: kill(2) takes plain integers and touches no memory. The negative pid
        // names the group from process_group(0); a pgid is not reused while it has members.
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        if matches!(finish, Finish::TimedOut | Finish::Cancelled) {
            child.wait().context("reaping stopped agent")?;
        }
        if let Some(path) = &llm_config {
            // Not part of the entry; a missing file just means the agent deleted it.
            let _ = fs::remove_file(path);
        }
        Ok(finish)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
        [[competitors]]
        name = "a"
        command = ["a", "{prompt}"]
        [[competitors]]
        name = "b"
        command = ["b", "-p", "{prompt}"]
        [judge]
        name = "j"
        command = ["j", "{prompt}"]
    "#;

    #[test]
    fn parses_valid_config_with_default_skills() {
        let c = Config::parse(GOOD).unwrap();
        assert_eq!(c.competitors.len(), 2);
        assert_eq!(c.ui_skills, ["hallmark"]);
        assert_eq!(c.competitors[0].timeout_secs, 300);
    }

    #[test]
    fn competitors_are_optional_in_config() {
        let c = Config::parse("[judge]\nname = \"j\"\ncommand = [\"j\", \"{prompt}\"]").unwrap();
        assert!(c.competitors.is_empty());
    }

    #[test]
    fn example_config_is_valid() {
        Config::parse(include_str!("../cagematch.example.toml")).unwrap();
    }

    #[test]
    fn default_llm_config_is_valid() {
        let llms =
            LlmConfig::load(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/llms.json"))).unwrap();
        assert!(
            llms.models
                .iter()
                .any(|m| m == "ollama-studio/qwen4:35b-a3b")
        );
    }

    #[test]
    fn rejects_llm_config_without_providers() {
        let err = |text: &str| LlmConfig::parse(text.to_owned()).unwrap_err().to_string();
        assert!(err(r#"{"provider": {}}"#).contains("providers"));
        assert!(err("{").contains("JSON"));
    }

    #[test]
    fn pool_adds_llm_models_not_already_in_config() {
        let config = Config::parse(&GOOD.replace("name = \"b\"", "name = \"p/x\"")).unwrap();
        let llms = LlmConfig::parse(
            r#"{"providers": {"p": {"models": {"x": {}, "y": {}}}, "q": {}}}"#.to_owned(),
        )
        .unwrap();
        assert_eq!(llms.models, ["p/x", "p/y"]);
        let pool = config.pool(&llms);
        let names: Vec<&str> = pool.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["a", "p/x", "p/y"]);
        assert_eq!(
            pool[1].command,
            ["b", "-p", "{prompt}"],
            "config entry wins"
        );
        assert_eq!(
            pool[2].command,
            ["opencode", "run", "--auto", "--model", "p/y", "{prompt}"]
        );
    }

    #[test]
    fn rejects_bad_configs() {
        let zero = GOOD.replace("name = \"b\"", "name = \"b\"\ntimeout_secs = 0");
        assert!(
            Config::parse(&zero)
                .unwrap_err()
                .to_string()
                .contains("timeout")
        );
        let judge_limit = GOOD.replace("name = \"j\"", "name = \"j\"\ntimeout_secs = 9");
        assert!(
            Config::parse(&judge_limit).is_err(),
            "judge has no time limit"
        );
        let one = GOOD.replacen("name = \"b\"", "name = \"a\"", 1);
        assert!(
            Config::parse(&one)
                .unwrap_err()
                .to_string()
                .contains("duplicate")
        );
        let no_placeholder = GOOD.replace("[\"j\", \"{prompt}\"]", "[\"j\"]");
        assert!(
            Config::parse(&no_placeholder)
                .unwrap_err()
                .to_string()
                .contains("{prompt}")
        );
        let empty = GOOD.replace("[\"a\", \"{prompt}\"]", "[]");
        assert!(
            Config::parse(&empty)
                .unwrap_err()
                .to_string()
                .contains("empty command")
        );
        assert!(Config::parse(&format!("{GOOD}\nbogus = 1")).is_err());
    }

    #[test]
    fn parses_winner_line() {
        assert_eq!(parse_winner("blah\nWINNER: entry-2\n"), Some("entry-2"));
        assert_eq!(parse_winner("**WINNER: `entry-3`**"), Some("entry-3"));
        assert_eq!(
            parse_winner("WINNER: entry-1\nWINNER: entry-2"),
            Some("entry-2")
        );
        assert_eq!(parse_winner("no verdict here"), None);
        assert_eq!(parse_winner("WINNER:"), None);
    }

    #[test]
    fn prompt_mentions_skills_only_when_given() {
        assert!(!competitor_prompt("t", &[], 300).contains("skills"));
        assert!(
            competitor_prompt("t", &["hallmark".into()], 300)
                .contains("Use these skills: hallmark.")
        );
    }
}
