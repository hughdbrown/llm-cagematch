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
//! working directory while they run. A provider whose `package` is `claude-cli`,
//! `codex-cli` or `agy-cli` is a subscription: its models run in that vendor's
//! own program, with API keys hidden so the program uses its login.
//!
//! Before any match, every agent is checked: its server is pinged (if remote)
//! and its port tried (if the server URL names one), then it must answer a
//! test prompt. The match only starts when every check passes.

use anyhow::{Context, Result, bail, ensure};
use llm_config_files::{Access as FileAccess, Format, Model};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

/// Placeholder older configs put in commands; prompts now arrive on stdin.
const PROMPT_PLACEHOLDER: &str = "{prompt}";

/// File name opencode reads as project config from its working directory.
const OPENCODE_CONFIG_FILE: &str = "opencode.json";

/// Preflight question every agent must answer, and the word the answer must contain.
pub const CHECK_PROMPT: &str = "Tell me the capital of France. Answer in one word.";
const CHECK_ANSWER: &str = "paris";
/// Longest the judge may take to answer the preflight question. A competitor
/// gets its own `timeout_secs`: a cold model load can take minutes.
const JUDGE_CHECK_SECS: u64 = 300;
/// Longest a ping or a port connection may take.
const NETWORK_TIMEOUT: Duration = Duration::from_secs(3);

/// Variables that make a vendor's program use a key, or another server, instead
/// of its subscription login.
const KEY_VARS: [&str; 12] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CODEX_API_KEY",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_GENAI_USE_VERTEXAI",
];

/// How an agent's model is reached and paid for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Access {
    /// Served on this machine.
    Local,
    /// Served by another machine on the network.
    Network,
    /// A vendor's own program on its subscription login; API keys are hidden from it.
    Subscription,
    /// Billed to an API key.
    ApiKey,
    /// A hosted model paid by subscription, such as an Ollama `:cloud` model.
    Cloud,
    /// A command from the TOML config, which sees the environment unchanged.
    #[default]
    Custom,
}

impl Access {
    /// The kind of access, in words.
    pub fn as_str(self) -> &'static str {
        match self {
            Access::Local => "local",
            Access::Network => "network",
            Access::Subscription => "subscription",
            Access::ApiKey => "API key",
            Access::Cloud => "cloud subscription",
            Access::Custom => "custom command",
        }
    }
}

/// A competing LLM agent.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Competitor {
    pub name: String,
    /// Program and arguments; the prompt arrives on stdin.
    pub command: Vec<String>,
    /// Seconds the competitor may work before it is stopped and its partial work judged.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(skip)]
    pub access: Access,
}

fn default_timeout_secs() -> u64 {
    300
}

impl Competitor {
    /// A competitor that runs a model from the LLM config: in its vendor's program
    /// if the provider's package names one, else in opencode.
    fn from_model(model: &Model) -> Self {
        let name = model.full_name();
        let id = model.model_id.as_deref().unwrap_or(&model.name);
        // These packages must never reach opencode, which would fetch them from npm.
        let vendor: Option<&[&str]> = match model.provider.package.as_deref().map(str::trim) {
            Some("claude-cli") => Some(&["claude", "-p", "--dangerously-skip-permissions"]),
            // Agents run in a temp directory, which is not a git repo; codex refuses that without the flag.
            Some("codex-cli") => Some(&[
                "codex",
                "exec",
                "--sandbox",
                "workspace-write",
                "--skip-git-repo-check",
            ]),
            // No -p: with it, agy ignores stdin.
            Some("agy-cli") => Some(&["agy", "--dangerously-skip-permissions"]),
            _ => None,
        };
        let access = match &model.access {
            _ if vendor.is_some() => Access::Subscription,
            FileAccess::Subscription { .. } => Access::Cloud,
            FileAccess::PayAsYouGo { .. } => Access::ApiKey,
            FileAccess::Local { base_url, .. } => {
                if Endpoint::parse(base_url).is_some_and(|e| !e.is_remote()) {
                    Access::Local
                } else {
                    Access::Network
                }
            }
        };
        let (program, id) = match vendor {
            Some(program) => (program, id),
            None => (&["opencode", "run", "--auto"][..], name.as_str()),
        };
        Self {
            command: program
                .iter()
                .chain(&["--model", id])
                .map(|&a| a.to_owned())
                .collect(),
            name,
            timeout_secs: default_timeout_secs(),
            access,
        }
    }
}

/// The judging LLM agent. It has no time limit.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Judge {
    pub name: String,
    /// Program and arguments; the prompt arrives on stdin. In the config file it may
    /// be left out when `name` is a competitor or a model; see [`Config::judge`].
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(skip)]
    pub access: Access,
}

impl From<&Competitor> for Judge {
    fn from(c: &Competitor) -> Self {
        Self {
            name: c.name.clone(),
            command: c.command.clone(),
            access: c.access,
        }
    }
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

/// The value of an agent command's `--model` or `-m` option.
fn model_arg(command: &[String]) -> Option<&str> {
    let at = command.iter().position(|a| a == "--model" || a == "-m")?;
    command.get(at + 1).map(String::as_str)
}

/// Whether two agent commands run the same model: they are identical, or have the
/// same program and `--model` and differ only in other options.
pub fn same_model(a: &[String], b: &[String]) -> bool {
    a == b || (a.first() == b.first() && model_arg(a).is_some() && model_arg(a) == model_arg(b))
}

fn check_agent(name: &str, command: &[String]) -> Result<()> {
    ensure!(!name.trim().is_empty(), "agent name must not be empty");
    ensure!(
        !command.iter().any(|a| a.contains(PROMPT_PLACEHOLDER)),
        "agent '{name}' command contains {PROMPT_PLACEHOLDER}; remove it, the prompt is now sent on stdin"
    );
    Ok(())
}

/// Read a config file; if it is missing, say which `example` to copy or `flag` to pass.
fn read_config(path: &Path, what: &str, example: &str, flag: &str) -> Result<String> {
    fs::read_to_string(path).map_err(|e| {
        let shown = path.display();
        let context = if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "{what} {shown} not found; copy {example} from the llm-cagematch \
                 source folder to {shown}, or pass {flag} FILE"
            )
        } else {
            format!("reading {what} {shown}")
        };
        anyhow::Error::new(e).context(context)
    })
}

impl Config {
    /// Read and validate a config file.
    pub fn load(path: &Path) -> Result<Self> {
        let text = read_config(path, "config", "cagematch.example.toml", "--config")?;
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
                !c.command.is_empty(),
                "agent '{}' has an empty command",
                c.name
            );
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
            if !pool.iter().any(|c| c.name == model.name) {
                pool.push(model.clone());
            }
        }
        pool
    }

    /// The judge, with its command taken from the `pool` member it names if it has none.
    pub fn judge(&self, pool: &[Competitor]) -> Result<Judge> {
        if !self.judge.command.is_empty() {
            return Ok(self.judge.clone());
        }
        let name = &self.judge.name;
        pool.iter()
            .find(|c| &c.name == name)
            .map(Judge::from)
            .with_context(|| {
                format!("judge '{name}' has no command and is not a model in the LLM config")
            })
    }
}

/// The LLM server config: an opencode v2 config file, JSON with comments allowed.
#[derive(Debug, Clone)]
pub struct LlmConfig {
    /// The file as read; written verbatim as each opencode agent's project config.
    pub text: String,
    /// Every `provider/model` it defines and does not disable, ready to compete.
    pub models: Vec<Competitor>,
    /// Server of each `provider/model` that has a `settings.baseURL`.
    pub endpoints: HashMap<String, Endpoint>,
    /// Providers and models in the file that were left out, and why.
    pub warnings: Vec<String>,
}

impl LlmConfig {
    /// Read and validate an LLM config file.
    pub fn load(path: &Path) -> Result<Self> {
        let text = read_config(path, "LLM config", "llms.json", "--llms")?;
        Self::parse(text).with_context(|| format!("invalid LLM config {}", path.display()))
    }

    /// Parse and validate LLM config text.
    pub fn parse(text: String) -> Result<Self> {
        // Parse before detecting: the parse error says where the syntax is wrong.
        let file = Format::LATEST.parse(&text)?;
        let format = Format::detect(&text)?;
        ensure!(
            format == Format::LATEST,
            "found {format} config, need {} (\"providers\", not \"provider\")",
            Format::LATEST
        );
        let models = file.models.iter().map(Competitor::from_model).collect();
        let endpoints = file
            .models
            .iter()
            .filter_map(|m| Some((m.full_name(), Endpoint::parse(m.access.base_url()?)?)))
            .collect();
        Ok(Self {
            text,
            models,
            endpoints,
            warnings: file.warnings,
        })
    }

    /// The server behind an agent command's `--model provider/model`, if the
    /// model is defined here.
    pub fn endpoint(&self, command: &[String]) -> Option<&Endpoint> {
        self.endpoints.get(model_arg(command)?)
    }
}

/// Host and optional explicit port of an LLM server URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: Option<u16>,
}

impl Endpoint {
    /// Parse `scheme://[user@]host[:port][/path]`; IPv6 hosts go in brackets.
    pub fn parse(url: &str) -> Option<Self> {
        let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
        let authority = rest.split(['/', '?', '#']).next()?;
        let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
        let (host, port) = match authority.strip_prefix('[') {
            Some(v6) => {
                let (host, after) = v6.split_once(']')?;
                (host, after.strip_prefix(':'))
            }
            None => match authority.rsplit_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            },
        };
        let port = match port {
            Some(p) => Some(p.parse().ok()?),
            None => None,
        };
        (!host.is_empty()).then(|| Self {
            host: host.to_owned(),
            port,
        })
    }

    /// Whether the server is on another machine.
    pub fn is_remote(&self) -> bool {
        !matches!(self.host.as_str(), "localhost" | "127.0.0.1" | "::1")
    }
}

/// The process that runs an agent `command`, with API keys hidden from a subscription.
fn agent_process(command: &[String], access: Access) -> Command {
    let mut process = Command::new(&command[0]);
    process.args(&command[1..]);
    if access == Access::Subscription {
        for var in KEY_VARS {
            process.env_remove(var);
        }
    }
    process
}

/// One ICMP echo to `host`, using the system `ping`.
pub fn ping(host: &str, limit: Duration) -> Result<()> {
    let mut child = Command::new("ping")
        .args(["-c", "1", host])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("running ping")?;
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().context("waiting for ping")? {
            ensure!(status.success(), "ping {host}: no reply");
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("ping {host}: no reply within {}s", limit.as_secs());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Whether a TCP connection to `host:port` opens within `limit`.
pub fn port_open(host: &str, port: u16, limit: Duration) -> Result<()> {
    let addrs = (host, port)
        .to_socket_addrs()
        .with_context(|| format!("resolving {host}"))?;
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, limit).is_ok() {
            return Ok(());
        }
    }
    bail!("port {port} on {host} is not open")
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
    /// Agent `index` (competitors, then the judge) is being checked; output goes to `log`.
    Checking { index: usize, log: PathBuf },
    /// Agent `index` finished its check; `error` says why it failed.
    Checked { index: usize, error: Option<String> },
    /// Competitor `index` started; its output goes to `log`.
    Started { index: usize, log: PathBuf },
    /// Competitor `index` stopped; `empty` if it left nothing in its directory.
    Finished {
        index: usize,
        finish: Finish,
        empty: bool,
    },
    /// The judge started; its verdict goes to `log`.
    Judging { log: PathBuf },
}

impl Finish {
    /// How the run ended, in words.
    pub fn as_str(self) -> &'static str {
        match self {
            Finish::Completed => "completed",
            Finish::Failed => "failed",
            Finish::TimedOut => "timed out",
            Finish::Cancelled => "cancelled",
        }
    }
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
    /// Name of the competitor the judge picked, if its verdict named one and
    /// not every competitor failed.
    pub winner: Option<String>,
    pub verdict_path: PathBuf,
}

/// Whether no entry is worth a win. Being stopped at the time limit is not a failure.
fn all_failed(entries: &[Entry]) -> bool {
    entries.iter().all(|e| e.finish == Finish::Failed)
}

impl Outcome {
    /// Who won, or why nobody did.
    pub fn headline(&self) -> String {
        match &self.winner {
            Some(w) => format!("Winner: {w}"),
            None if all_failed(&self.entries) => "No winner: every model failed".to_owned(),
            None => "Judge named no winner".to_owned(),
        }
    }
}

/// A file-name-safe version of `text`: runs of other characters become `-`.
pub fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches(['-', '.']);
    if out.is_empty() {
        "match".to_owned()
    } else {
        out.to_owned()
    }
}

/// Copy a finished match in `out` to `dest`: one folder per entry, named after
/// its model, plus task.md, verdict.md (if the judge wrote one) and results.md,
/// which maps the verdict's entry labels to models. `dest` must be new or empty.
pub fn export(
    out: &Path,
    task: &str,
    entries: &[Entry],
    winner: Option<&str>,
    dest: &Path,
) -> Result<()> {
    ensure!(
        !dest.exists() || fs::read_dir(dest)?.next().is_none(),
        "{} already exists and is not empty",
        dest.display()
    );
    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    let mut rows = String::new();
    let mut used = HashSet::new();
    for e in entries {
        let mut folder = slug(&e.name);
        if !used.insert(folder.clone()) {
            folder = format!("{folder}-{}", e.label);
            used.insert(folder.clone());
        }
        copy_dir(&out.join("arena").join(&e.label), &dest.join(&folder))?;
        rows.push_str(&format!(
            "| {} | {} | {folder}/ | {} |\n",
            e.label,
            e.name,
            e.finish.as_str()
        ));
    }
    fs::write(dest.join("task.md"), task).context("writing task.md")?;
    let verdict = out.join("verdict.md");
    if verdict.exists() {
        fs::copy(&verdict, dest.join("verdict.md")).context("copying verdict.md")?;
    }
    let title = task
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("Match");
    let results = format!(
        "# {title}\n\nWinner: {}\n\n| Entry | Model | Folder | Run |\n|---|---|---|---|\n{rows}",
        winner.unwrap_or("none named")
    );
    fs::write(dest.join("results.md"), results).context("writing results.md")?;
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for item in fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let item = item?;
        let (kind, dst) = (item.file_type()?, to.join(item.file_name()));
        if kind.is_dir() {
            copy_dir(&item.path(), &dst)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(item.path())?, &dst)
                .with_context(|| format!("linking {}", dst.display()))?;
        } else {
            fs::copy(item.path(), &dst).with_context(|| format!("copying to {}", dst.display()))?;
        }
    }
    Ok(())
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
    /// LLM config: given to opencode agents, and used to find servers to check.
    pub llms: LlmConfig,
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
        self.preflight(&logs)?;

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
            self.judge.access,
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
        let winner = parse_winner(&verdict)
            .filter(|_| !all_failed(&entries))
            .and_then(|label| entries.iter().find(|e| e.label == label))
            .map(|e| e.name.clone());
        Ok(Outcome {
            entries,
            winner,
            verdict_path,
        })
    }

    /// Check every competitor and the judge in parallel; fail if any check fails.
    fn preflight(&self, logs: &Path) -> Result<()> {
        let agents: Vec<(&str, &[String], Access, u64)> = self
            .competitors
            .iter()
            .map(|c| {
                (
                    c.name.as_str(),
                    c.command.as_slice(),
                    c.access,
                    c.timeout_secs,
                )
            })
            .chain([(
                self.judge.name.as_str(),
                self.judge.command.as_slice(),
                self.judge.access,
                JUDGE_CHECK_SECS,
            )])
            .collect();
        let failures: Vec<String> = thread::scope(|scope| {
            let handles: Vec<_> = agents
                .iter()
                .enumerate()
                .map(|(index, &(name, command, access, secs))| {
                    scope.spawn(move || {
                        let limit = Duration::from_secs(secs);
                        self.check(index, name, command, access, limit, logs)
                            .err()
                            .map(|e| format!("{name}: {e:#}"))
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().expect("check thread panicked"))
                .collect()
        });
        ensure!(!self.cancel.load(Ordering::Relaxed), "match cancelled");
        ensure!(
            failures.is_empty(),
            "preflight failed; {}",
            failures.join("; ")
        );
        Ok(())
    }

    /// Check one agent: ping its server if remote, try its port if the URL names
    /// one, then require a correct answer to the test prompt.
    fn check(
        &self,
        index: usize,
        name: &str,
        command: &[String],
        access: Access,
        limit: Duration,
        logs: &Path,
    ) -> Result<()> {
        let label = if index < self.competitors.len() {
            format!("entry-{}", index + 1)
        } else {
            "judge".to_owned()
        };
        let log = logs.join(format!("check-{label}.log"));
        let _ = self.events.send(Event::Checking {
            index,
            log: log.clone(),
        });
        let result = (|| -> Result<()> {
            if let Some(server) = self.llms.endpoint(command) {
                if server.is_remote() {
                    ping(&server.host, NETWORK_TIMEOUT)?;
                }
                if let Some(port) = server.port {
                    port_open(&server.host, port, NETWORK_TIMEOUT)?;
                }
            }
            let work = tempfile::Builder::new()
                .prefix("cagematch-check-")
                .tempdir()
                .context("creating check directory")?;
            let finish = self.run_agent(
                name,
                command,
                access,
                CHECK_PROMPT,
                work.path(),
                &log,
                Some(limit),
            )?;
            ensure!(
                finish == Finish::Completed,
                "test prompt {}",
                match finish {
                    Finish::TimedOut => format!("got no answer within {}s", limit.as_secs()),
                    Finish::Cancelled => "was cancelled".to_owned(),
                    _ => "exited with an error".to_owned(),
                }
            );
            let answer = fs::read_to_string(&log).unwrap_or_default();
            ensure!(
                answer.to_lowercase().contains(CHECK_ANSWER),
                "answer to the test prompt does not mention Paris"
            );
            Ok(())
        })();
        if let Err(e) = &result {
            // The log is where the user looks; record why the check failed.
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log) {
                let _ = writeln!(f, "\ncheck failed: {e:#}");
            }
        }
        let _ = self.events.send(Event::Checked {
            index,
            error: result.as_ref().err().map(|e| format!("{e:#}")),
        });
        result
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
                agent.access,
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
        let empty = fs::read_dir(work.path()).is_ok_and(|mut files| files.next().is_none());
        let _ = self.events.send(Event::Finished {
            index,
            finish,
            empty,
        });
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

    /// Run `command` in `dir` with `prompt` on stdin, sending stdout and stderr to `log`. Stops at `limit`,
    /// if given, or on cancel. Whatever the agent left running in its process group
    /// is killed. An `opencode` agent gets the LLM config as its project config.
    #[allow(clippy::too_many_arguments)]
    fn run_agent(
        &self,
        name: &str,
        command: &[String],
        access: Access,
        prompt: &str,
        dir: &Path,
        log: &Path,
        limit: Option<Duration>,
    ) -> Result<Finish> {
        // A file on stdin, not an argument: agents parse an argument starting with `-` as an option.
        let mut prompt_file = tempfile::tempfile().context("creating prompt file")?;
        prompt_file
            .write_all(prompt.as_bytes())
            .and_then(|()| prompt_file.rewind())
            .context("writing prompt file")?;
        let llm_config = (Path::new(&command[0]).file_name() == Some("opencode".as_ref()))
            .then(|| dir.join(OPENCODE_CONFIG_FILE));
        if let Some(path) = &llm_config {
            fs::write(path, &self.llms.text)
                .with_context(|| format!("writing {}", path.display()))?;
        }
        let out = File::create(log).with_context(|| format!("creating log {}", log.display()))?;
        let err = out.try_clone().context("duplicating log handle")?;
        let mut child = agent_process(command, access)
            .current_dir(dir)
            .stdin(prompt_file)
            .stdout(out)
            .stderr(err)
            // Own process group, so background jobs the agent starts can be killed with it.
            .process_group(0)
            .spawn()
            .with_context(|| format!("starting '{name}' ({})", command[0]))?;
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
        command = ["a"]
        [[competitors]]
        name = "b"
        command = ["b", "-p"]
        [judge]
        name = "j"
        command = ["j"]
    "#;

    #[test]
    fn same_model_ignores_other_options_but_needs_a_model() {
        let cmd = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let opus = cmd("claude -p --model opus");
        assert!(same_model(&opus, &cmd("claude --model opus -x")));
        assert!(!same_model(&opus, &cmd("claude --model sonnet")));
        assert!(!same_model(&opus, &cmd("other --model opus")));
        assert!(same_model(&cmd("codex"), &cmd("codex")));
        assert!(!same_model(&cmd("sh a"), &cmd("sh b")));
    }

    #[test]
    fn parses_valid_config_with_default_skills() {
        let c = Config::parse(GOOD).unwrap();
        assert_eq!(c.competitors.len(), 2);
        assert_eq!(c.ui_skills, ["hallmark"]);
        assert_eq!(c.competitors[0].timeout_secs, 300);
    }

    #[test]
    fn competitors_are_optional_in_config() {
        let c = Config::parse("[judge]\nname = \"j\"\ncommand = [\"j\"]").unwrap();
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
                .any(|m| m.name == "ollama-studio/qwen4:35b-a3b")
        );
        // The example config's judge is a subscription model of the default LLM config.
        let config = Config::parse(include_str!("../cagematch.example.toml")).unwrap();
        let judge = config.judge(&config.pool(&llms)).unwrap();
        assert_eq!(judge.access, Access::Subscription);
    }

    #[test]
    fn llm_config_tells_the_kinds_of_access_apart() {
        let llms = LlmConfig::parse(
            r#"{"providers": {
                "here": {"settings": {"baseURL": "http://127.0.0.1:1/v1"}, "models": {"m": {}, "m:cloud": {}}},
                "lan": {"settings": {"baseURL": "http://10.0.0.9:1/v1"}, "models": {"m": {}}},
                "anthropic": {"env": ["ANTHROPIC_API_KEY"], "models": {"m": {}}},
                "claude": {"package": "claude-cli", "models": {"opus": {}}},
                "chatgpt": {"package": "codex-cli", "models": {"gpt": {}}},
                "gemini": {"package": "agy-cli", "models": {"g": {}}}
            }}"#
            .to_owned(),
        )
        .unwrap();
        let got: HashMap<&str, (Access, String)> = llms
            .models
            .iter()
            .map(|c| (c.name.as_str(), (c.access, c.command.join(" "))))
            .collect();
        let opencode = |m: &str| format!("opencode run --auto --model {m}");
        for (name, access, command) in [
            ("here/m", Access::Local, opencode("here/m")),
            ("here/m:cloud", Access::Cloud, opencode("here/m:cloud")),
            ("lan/m", Access::Network, opencode("lan/m")),
            ("anthropic/m", Access::ApiKey, opencode("anthropic/m")),
            (
                "claude/opus",
                Access::Subscription,
                "claude -p --dangerously-skip-permissions --model opus".to_owned(),
            ),
            (
                "chatgpt/gpt",
                Access::Subscription,
                "codex exec --sandbox workspace-write --skip-git-repo-check --model gpt".to_owned(),
            ),
            (
                "gemini/g",
                Access::Subscription,
                "agy --dangerously-skip-permissions --model g".to_owned(),
            ),
        ] {
            assert_eq!(got[name], (access, command), "{name}");
        }
    }

    #[test]
    fn only_a_subscription_hides_api_keys() {
        let hidden = |access| {
            agent_process(&["claude".to_owned()], access)
                .get_envs()
                .any(|(k, v)| k == "ANTHROPIC_API_KEY" && v.is_none())
        };
        assert!(hidden(Access::Subscription));
        assert!(!hidden(Access::ApiKey));
        assert!(!hidden(Access::Custom));
    }

    #[test]
    fn judge_without_a_command_is_looked_up_by_name() {
        let toml = |name: &str| format!("[judge]\nname = \"{name}\"");
        let llms = LlmConfig::parse(
            r#"{"providers": {"claude": {"package": "claude-cli", "models": {"opus": {}}}}}"#
                .to_owned(),
        )
        .unwrap();
        let judge = |name: &str| {
            let config = Config::parse(&toml(name)).unwrap();
            config.judge(&config.pool(&llms))
        };
        let found = judge("claude/opus").unwrap();
        assert_eq!(found.access, Access::Subscription);
        assert_eq!(found.command[0], "claude");
        let missing = judge("claude/typo").unwrap_err().to_string();
        assert!(missing.contains("claude/typo"), "{missing}");
    }

    #[test]
    fn rejects_llm_config_without_providers() {
        let err = |text: &str| LlmConfig::parse(text.to_owned()).unwrap_err().to_string();
        assert!(err(r#"{"provider": {}}"#).contains("providers"));
        assert!(err("{").contains("line 1"), "{}", err("{"));
        assert!(err("{}").contains("opencode"));
    }

    #[test]
    fn llm_config_allows_comments_disabled_models_and_model_servers() {
        let text = r#"{
            // comments and trailing commas are opencode syntax
            "providers": {"p": {
                "settings": {"baseURL": "http://h:9/v1"},
                "models": {
                    "x": {},
                    "y": {"settings": {"baseURL": "http://other:8/v1"}},
                    "z": {"disabled": true},
                },
            }},
        }"#;
        let llms = LlmConfig::parse(text.to_owned()).unwrap();
        assert_eq!(llms.text, text, "agents get the file verbatim");
        let names: Vec<&str> = llms.models.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["p/x", "p/y"]);
        assert_eq!(llms.endpoints["p/x"].host, "h");
        assert_eq!(llms.endpoints["p/y"].host, "other");
        assert_eq!(llms.warnings.len(), 1, "{:?}", llms.warnings);
        assert!(llms.warnings[0].contains("p/z is disabled"));
    }

    #[test]
    fn pool_adds_llm_models_not_already_in_config() {
        let config = Config::parse(&GOOD.replace("name = \"b\"", "name = \"p/x\"")).unwrap();
        let llms = LlmConfig::parse(
            r#"{"providers": {"p": {"models": {"x": {}, "y": {}}}, "q": {}}}"#.to_owned(),
        )
        .unwrap();
        let pool = config.pool(&llms);
        let names: Vec<&str> = pool.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["a", "p/x", "p/y"]);
        assert_eq!(pool[1].command, ["b", "-p"], "config entry wins");
        assert_eq!(
            pool[2].command,
            ["opencode", "run", "--auto", "--model", "p/y"]
        );
    }

    #[test]
    fn parses_server_urls() {
        let ep = |url| Endpoint::parse(url);
        let e = |host: &str, port| {
            Some(Endpoint {
                host: host.to_owned(),
                port,
            })
        };
        assert_eq!(
            ep("http://10.0.0.222:11434/v1"),
            e("10.0.0.222", Some(11434))
        );
        assert_eq!(ep("https://api.example.com/v1"), e("api.example.com", None));
        assert_eq!(ep("http://user:pw@host:8080"), e("host", Some(8080)));
        assert_eq!(ep("http://[::1]:11434/v1"), e("::1", Some(11434)));
        assert_eq!(ep("http://host:notaport/v1"), None);
        assert_eq!(ep("http:///v1"), None);
        assert!(!ep("http://localhost:1").unwrap().is_remote());
        assert!(ep("http://studio.local:1").unwrap().is_remote());
    }

    #[test]
    fn finds_the_server_behind_a_command() {
        let llms = LlmConfig::parse(
            r#"{"providers": {"p": {"settings": {"baseURL": "http://h:9/v1"}, "models": {"x": {}}},
                              "q": {"models": {"y": {}}}}}"#
                .to_owned(),
        )
        .unwrap();
        let cmd = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let server = llms.endpoint(&cmd(&["opencode", "run", "--model", "p/x"]));
        assert_eq!(
            server.map(|s| (s.host.as_str(), s.port)),
            Some(("h", Some(9)))
        );
        assert!(llms.endpoint(&cmd(&["opencode", "-m", "q/y"])).is_none());
        assert!(
            llms.endpoint(&cmd(&["claude", "--model", "opus"]))
                .is_none()
        );
    }

    #[test]
    fn network_checks_report_open_and_closed_ports() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = listener.local_addr().unwrap().port();
        port_open("127.0.0.1", open, NETWORK_TIMEOUT).unwrap();
        drop(listener);
        let err = port_open("127.0.0.1", open, NETWORK_TIMEOUT).unwrap_err();
        assert!(err.to_string().contains("not open"), "{err:#}");
        ping("127.0.0.1", NETWORK_TIMEOUT).unwrap();
    }

    #[test]
    fn slugs_are_file_name_safe() {
        assert_eq!(
            slug("ollama-studio/qwen4:35b-a3b"),
            "ollama-studio-qwen4-35b-a3b"
        );
        assert_eq!(
            slug("Write primes.py that prints!"),
            "Write-primes.py-that-prints"
        );
        assert_eq!(slug("  ../  "), "match");
    }

    #[test]
    fn export_copies_entries_by_model_with_a_results_table() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("run");
        for label in ["entry-1", "entry-2"] {
            fs::create_dir_all(out.join("arena").join(label).join("src")).unwrap();
            fs::write(out.join("arena").join(label).join("src/main.py"), label).unwrap();
        }
        fs::write(out.join("verdict.md"), "WINNER: entry-2").unwrap();
        let entries = [
            Entry {
                label: "entry-1".into(),
                name: "p/a:1".into(),
                finish: Finish::TimedOut,
            },
            Entry {
                label: "entry-2".into(),
                name: "claude".into(),
                finish: Finish::Completed,
            },
        ];
        let dest = tmp.path().join("results/primes");

        export(&out, "Write primes\nmore", &entries, Some("claude"), &dest).unwrap();

        assert_eq!(
            fs::read_to_string(dest.join("p-a-1/src/main.py")).unwrap(),
            "entry-1"
        );
        assert_eq!(
            fs::read_to_string(dest.join("claude/src/main.py")).unwrap(),
            "entry-2"
        );
        assert_eq!(
            fs::read_to_string(dest.join("verdict.md")).unwrap(),
            "WINNER: entry-2"
        );
        let results = fs::read_to_string(dest.join("results.md")).unwrap();
        assert!(
            results.starts_with("# Write primes\n\nWinner: claude"),
            "{results}"
        );
        assert!(
            results.contains("| entry-1 | p/a:1 | p-a-1/ | timed out |"),
            "{results}"
        );
        let again = export(&out, "t", &entries, None, &dest).unwrap_err();
        assert!(
            again.to_string().contains("not empty"),
            "never overwrites: {again:#}"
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
        let old_placeholder = GOOD.replace("[\"j\"]", "[\"j\", \"{prompt}\"]");
        assert!(
            Config::parse(&old_placeholder)
                .unwrap_err()
                .to_string()
                .contains("sent on stdin")
        );
        let empty = GOOD.replace("[\"a\"]", "[]");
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
