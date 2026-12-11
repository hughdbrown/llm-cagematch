mod tui;

use anyhow::{Context, Result};
use clap::Parser;
use llm_cagematch::{Config, LlmConfig};
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

/// Pit LLM agents against each other on one task and let a judge LLM pick the winner.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// File holding the task prompt; it can be edited in the UI.
    prompt_file: Option<PathBuf>,
    /// Config file with the judge and any extra competitors.
    #[arg(short, long, default_value = "cagematch.toml")]
    config: PathBuf,
    /// LLM server config: an opencode v2 config file.
    #[arg(short, long, default_value = "llms.json")]
    llms: PathBuf,
    /// Output directory [default: cagematch-runs/<unix-time>].
    #[arg(short, long)]
    out: Option<PathBuf>,
    /// Start with UI skills on (toggle with `u` in the UI).
    #[arg(long)]
    ui: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::load(&cli.config)?;
    let llms = LlmConfig::load(&cli.llms)?;
    for warning in &llms.warnings {
        eprintln!("{}: {warning}", cli.llms.display());
    }
    let prompt = match &cli.prompt_file {
        Some(path) => fs::read_to_string(path)
            .with_context(|| format!("reading prompt {}", path.display()))?,
        None => String::new(),
    };
    let pool = config.pool(&llms);
    let judge = config
        .judge(&pool)
        .with_context(|| format!("invalid config {}", cli.config.display()))?;
    let mut app = tui::App::new(
        pool,
        judge,
        llms,
        config.ui_skills,
        cli.ui,
        &prompt,
        cli.out,
    );

    let mut terminal = ratatui::init();
    let result = (|| -> Result<()> {
        while !app.quit {
            app.tick();
            terminal.draw(|frame| app.render(frame))?;
            if event::poll(Duration::from_millis(200))?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                app.key(key);
            }
        }
        Ok(())
    })();
    app.shutdown();
    ratatui::restore();
    if let Some(summary) = app.summary() {
        println!("{summary}");
    }
    result
}
