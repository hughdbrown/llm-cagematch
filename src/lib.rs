//! Pit several LLM command-line agents against each other on one task and let a
//! judge LLM pick the winner.
//!
//! Competitors run in parallel, each in its own fresh temporary directory so it
//! cannot see the other entries, and each under its own time limit. Every entry,
//! finished, failed or cut off at the limit, is moved into `<out>/arena/entry-N`
//! and judged as it stands. The judge runs inside `<out>/arena` with no time
//! limit and only sees anonymous entry labels, never model names.

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs::{self, File};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Placeholder in a command's arguments that is replaced by the prompt text.
pub const PROMPT_PLACEHOLDER: &str = "{prompt}";

/// A competing LLM agent.
#[derive(Debug, Deserialize)]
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

/// The judging LLM agent. It has no time limit.
#[derive(Debug, Deserialize)]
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
    pub competitors: Vec<Competitor>,
    pub judge: Judge,
    /// Skills competitors are told to use on UI tasks (`--ui`).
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
        ensure!(
            config.competitors.len() >= 2,
            "need at least two competitors, found {}",
            config.competitors.len()
        );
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

/// Run `command` in `dir`, sending stdout and stderr to `log`. With a `limit`,
/// the command's whole process group is killed when the limit passes.
fn run_agent(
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
    let out = File::create(log).with_context(|| format!("creating log {}", log.display()))?;
    let err = out.try_clone().context("duplicating log handle")?;
    let mut child = Command::new(&args[0])
        .args(&args[1..])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        // Own process group, so a timeout also kills the agent's subprocesses.
        .process_group(0)
        .spawn()
        .with_context(|| format!("starting '{name}' ({})", args[0]))?;
    let finished = |status: std::process::ExitStatus| {
        if status.success() {
            Finish::Completed
        } else {
            Finish::Failed
        }
    };
    let Some(limit) = limit else {
        return Ok(finished(child.wait().context("waiting for agent")?));
    };
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().context("waiting for agent")? {
            return Ok(finished(status));
        }
        thread::sleep(Duration::from_millis(100));
    }
    let pgid = libc::pid_t::try_from(child.id()).context("pid out of range")?;
    // SAFETY: kill(2) takes plain integers and touches no memory; the negative pid
    // names the group created by process_group(0), whose leader we have not reaped.
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
    child.wait().context("reaping timed-out agent")?;
    Ok(Finish::TimedOut)
}

/// Run one competitor in a fresh work dir, then move that dir to `arena/<label>`.
fn compete(
    agent: &Competitor,
    label: String,
    task: &str,
    skills: &[String],
    arena: &Path,
    logs: &Path,
) -> Result<Entry> {
    // Fresh dir outside `out`, so this competitor cannot find the other entries.
    let work = tempfile::Builder::new()
        .prefix("cagematch-")
        .tempdir()
        .context("creating work directory")?;
    let log = logs.join(format!("{label}.log"));
    let prompt = competitor_prompt(task, skills, agent.timeout_secs);
    let limit = Duration::from_secs(agent.timeout_secs);
    let finish = run_agent(
        &agent.name,
        &agent.command,
        &prompt,
        work.path(),
        &log,
        Some(limit),
    )
    .unwrap_or_else(|e| {
        eprintln!("[{label}] {}: {e:#}", agent.name);
        Finish::Failed
    });
    eprintln!("[{label}] {} done: {finish:?}", agent.name);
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

/// Run all competitors in parallel, then the judge. All output goes under `out`.
pub fn run_match(config: &Config, task: &str, skills: &[String], out: &Path) -> Result<Outcome> {
    let arena = out.join("arena");
    let logs = out.join("logs");
    for dir in [&arena, &logs] {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    fs::write(out.join("task.md"), task).context("writing task.md")?;

    let entries = thread::scope(|scope| {
        let handles: Vec<_> = config
            .competitors
            .iter()
            .enumerate()
            .map(|(i, agent)| {
                let label = format!("entry-{}", i + 1);
                eprintln!("[{label}] starting {}", agent.name);
                let (arena, logs) = (&arena, &logs);
                scope.spawn(move || compete(agent, label, task, skills, arena, logs))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("competitor thread panicked"))
            .collect::<Result<Vec<Entry>>>()
    })?;

    let labels: Vec<&str> = entries.iter().map(|e| e.label.as_str()).collect();
    eprintln!("[judge] running {}", config.judge.name);
    let verdict_path = out.join("verdict.md");
    let judged = run_agent(
        &config.judge.name,
        &config.judge.command,
        &judge_prompt(task, &labels),
        &arena,
        &verdict_path,
        None,
    )?;
    if judged != Finish::Completed {
        bail!(
            "judge '{}' failed; see {}",
            config.judge.name,
            verdict_path.display()
        );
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
    fn example_config_is_valid() {
        Config::parse(include_str!("../cagematch.example.toml")).unwrap();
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
        let single = r#"
            [[competitors]]
            name = "a"
            command = ["a", "{prompt}"]
            [judge]
            name = "j"
            command = ["j", "{prompt}"]
        "#;
        assert!(
            Config::parse(single)
                .unwrap_err()
                .to_string()
                .contains("two")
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
