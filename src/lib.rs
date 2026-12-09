//! Pit several LLM command-line agents against each other on one task and let a
//! judge LLM pick the winner.
//!
//! Each competitor runs, one after another, in its own fresh temporary directory
//! so it cannot see the other entries. Finished work is moved into
//! `<out>/arena/entry-N`; the judge then runs inside `<out>/arena` and only sees
//! anonymous entry labels, never model names.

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

/// One LLM agent: a display name and the argv that runs it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub name: String,
    /// Program and arguments; one argument must contain `{prompt}`.
    pub command: Vec<String>,
    /// Seconds the agent may run before it is killed.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_timeout_secs() -> u64 {
    300
}

/// Contents of the TOML config file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub competitors: Vec<Agent>,
    pub judge: Agent,
    /// Skills competitors are told to use on UI tasks (`--ui`).
    #[serde(default = "default_ui_skills")]
    pub ui_skills: Vec<String>,
}

fn default_ui_skills() -> Vec<String> {
    vec!["hallmark".to_owned()]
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
        let mut names = HashSet::new();
        for agent in config.competitors.iter().chain([&config.judge]) {
            ensure!(
                !agent.name.trim().is_empty(),
                "agent name must not be empty"
            );
            ensure!(
                !agent.command.is_empty(),
                "agent '{}' has an empty command",
                agent.name
            );
            ensure!(
                agent.command.iter().any(|a| a.contains(PROMPT_PLACEHOLDER)),
                "agent '{}' command has no {PROMPT_PLACEHOLDER} argument",
                agent.name
            );
            ensure!(
                agent.timeout_secs > 0,
                "agent '{}' timeout_secs must be positive",
                agent.name
            );
        }
        for agent in &config.competitors {
            ensure!(
                names.insert(agent.name.as_str()),
                "duplicate competitor name '{}'",
                agent.name
            );
        }
        Ok(config)
    }
}

/// How one competitor's run ended.
#[derive(Debug)]
pub struct Entry {
    pub label: String,
    pub name: String,
    pub succeeded: bool,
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
pub fn competitor_prompt(task: &str, skills: &[String]) -> String {
    let mut prompt = format!(
        "{task}\n\n---\nWork only inside the current directory. Write every file you \
         produce there. Your result will be judged against other entries, so deliver \
         your best, complete work.\n"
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

/// Run `agent` in `dir`, sending stdout and stderr to `log`. Returns whether it
/// exited 0 within its time limit; on timeout its whole process group is killed.
fn run_agent(agent: &Agent, prompt: &str, dir: &Path, log: &Path) -> Result<bool> {
    let args: Vec<String> = agent
        .command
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
        .with_context(|| format!("starting '{}' ({})", agent.name, args[0]))?;
    let deadline = Instant::now() + Duration::from_secs(agent.timeout_secs);
    loop {
        if let Some(status) = child.try_wait().context("waiting for agent")? {
            return Ok(status.success());
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let pgid = libc::pid_t::try_from(child.id()).context("pid out of range")?;
    // SAFETY: kill(2) takes plain integers and touches no memory; the negative pid
    // names the group created by process_group(0), whose leader we have not reaped.
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
    child.wait().context("reaping timed-out agent")?;
    eprintln!("'{}' timed out after {}s", agent.name, agent.timeout_secs);
    Ok(false)
}

/// Run every competitor in series, then the judge. All output goes under `out`.
pub fn run_match(config: &Config, task: &str, skills: &[String], out: &Path) -> Result<Outcome> {
    let arena = out.join("arena");
    let logs = out.join("logs");
    for dir in [&arena, &logs] {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    fs::write(out.join("task.md"), task).context("writing task.md")?;

    let prompt = competitor_prompt(task, skills);
    let mut entries = Vec::with_capacity(config.competitors.len());
    for (i, agent) in config.competitors.iter().enumerate() {
        let label = format!("entry-{}", i + 1);
        eprintln!("[{label}] running {}", agent.name);
        // Fresh dir outside `out`, so this competitor cannot find earlier entries.
        let work = tempfile::Builder::new()
            .prefix("cagematch-")
            .tempdir()
            .context("creating work directory")?;
        let log = logs.join(format!("{label}.log"));
        let succeeded = match run_agent(agent, &prompt, work.path(), &log) {
            Ok(ok) => ok,
            Err(e) => {
                eprintln!("[{label}] {}: {e:#}", agent.name);
                false
            }
        };
        if !succeeded {
            eprintln!("[{label}] {} failed; see {}", agent.name, log.display());
        }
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
        entries.push(Entry {
            label,
            name: agent.name.clone(),
            succeeded,
        });
    }

    let labels: Vec<&str> = entries.iter().map(|e| e.label.as_str()).collect();
    eprintln!("[judge] running {}", config.judge.name);
    let verdict_path = out.join("verdict.md");
    let judged = run_agent(
        &config.judge,
        &judge_prompt(task, &labels),
        &arena,
        &verdict_path,
    )?;
    if !judged {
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
        assert_eq!(c.judge.timeout_secs, 300);
    }

    #[test]
    fn example_config_is_valid() {
        Config::parse(include_str!("../cagematch.example.toml")).unwrap();
    }

    #[test]
    fn rejects_bad_configs() {
        let zero = GOOD.replace("name = \"j\"", "name = \"j\"\ntimeout_secs = 0");
        assert!(
            Config::parse(&zero)
                .unwrap_err()
                .to_string()
                .contains("timeout")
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
        assert!(!competitor_prompt("t", &[]).contains("skills"));
        assert!(
            competitor_prompt("t", &["hallmark".into()]).contains("Use these skills: hallmark.")
        );
    }
}
