use anyhow::{Context, Result};
use clap::Parser;
use llm_cagematch::{Config, Finish, load_llm_config, run_match};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Pit LLM agents against each other on one task and let a judge LLM pick the winner.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// File holding the task prompt.
    prompt_file: PathBuf,
    /// Config file listing competitors and the judge.
    #[arg(short, long, default_value = "cagematch.toml")]
    config: PathBuf,
    /// LLM server config: an opencode config file in JSON.
    #[arg(short, long, default_value = "llms.json")]
    llms: PathBuf,
    /// Output directory [default: cagematch-runs/<unix-time>].
    #[arg(short, long)]
    out: Option<PathBuf>,
    /// The task is a UI task: tell competitors to use the config's ui_skills.
    #[arg(long)]
    ui: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::load(&cli.config)?;
    let llms = load_llm_config(&cli.llms)?;
    let task = fs::read_to_string(&cli.prompt_file)
        .with_context(|| format!("reading prompt {}", cli.prompt_file.display()))?;
    anyhow::ensure!(!task.trim().is_empty(), "prompt file is empty");
    let out = match cli.out {
        Some(out) => out,
        None => {
            let secs = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            PathBuf::from("cagematch-runs").join(secs.to_string())
        }
    };
    anyhow::ensure!(
        !out.exists() || fs::read_dir(&out)?.next().is_none(),
        "output directory {} is not empty",
        out.display()
    );
    let skills = if cli.ui {
        config.ui_skills.as_slice()
    } else {
        &[]
    };

    let outcome = run_match(&config, &llms, &task, skills, &out)?;

    for e in &outcome.entries {
        let status = match e.finish {
            Finish::Completed => "completed",
            Finish::Failed => "failed; judged as is",
            Finish::TimedOut => "timed out; partial work judged",
        };
        println!("{}  {}  ({status})", e.label, e.name);
    }
    match &outcome.winner {
        Some(name) => println!("Winner: {name}"),
        None => println!("Judge named no winner"),
    }
    println!("Verdict: {}", outcome.verdict_path.display());
    Ok(())
}
