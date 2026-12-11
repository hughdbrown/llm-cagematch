//! Terminal UI: pick models, edit the prompt, then watch the match as an
//! accordion of models with a full-output overlay.

use anyhow::Result;
use llm_cagematch::{
    Competitor, Entry, Event as MatchEvent, Finish, Judge, LlmConfig, Match, Outcome, export,
    same_model, slug,
};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph};
use ratatui_textarea::{CursorMove, TextArea};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Output lines shown under an expanded model.
const TAIL_LINES: usize = 8;
/// Lines one page step scrolls the full-output overlay.
const PAGE: isize = 20;

/// Shift+↑ / Shift+↓: Mac keyboards have no Home/End without fn.
fn shifted(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::SHIFT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Models,
    Prompt,
}

/// Where a row's preflight check stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    NotYet,
    Checking,
    Passed,
    Failed,
}

/// One accordion row: a competitor, or the judge as the last row.
struct Row {
    name: String,
    /// Time limit in seconds; the judge has none.
    limit: Option<u64>,
    log: Option<PathBuf>,
    started: Option<Instant>,
    ended: Option<(Finish, Duration)>,
    /// The competitor stopped without leaving a file.
    empty: bool,
    check: Check,
    expanded: bool,
}

/// Scroll state of the full-output overlay; `follow` pins it to the end.
struct Overlay {
    scroll: usize,
    follow: bool,
}

/// A started match.
struct Run {
    task: String,
    out: PathBuf,
    rows: Vec<Row>,
    events: Receiver<MatchEvent>,
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<Outcome>>>,
    result: Option<Result<Outcome, String>>,
    cursor: usize,
    overlay: Option<Overlay>,
    /// The "save results to" path being edited, after `s`.
    save: Option<TextArea<'static>>,
    /// Outcome of the last save, shown in the footer until the next key.
    notice: Option<Result<String, String>>,
    /// `q` was pressed during the match; the next key answers whether to stop it.
    confirm_quit: bool,
}

pub struct App {
    pool: Vec<Competitor>,
    picked: Vec<bool>,
    cursor: usize,
    focus: Focus,
    prompt: TextArea<'static>,
    /// The judge from the config file.
    judge: Judge,
    /// Index in `pool` of the model the user chose to judge instead.
    chosen_judge: Option<usize>,
    llms: LlmConfig,
    ui_skills: Vec<String>,
    use_ui_skills: bool,
    out: Option<PathBuf>,
    status: String,
    run: Option<Run>,
    /// Summaries of the finished matches the user left with Esc.
    past: Vec<String>,
    pub quit: bool,
}

impl App {
    pub fn new(
        pool: Vec<Competitor>,
        judge: Judge,
        llms: LlmConfig,
        ui_skills: Vec<String>,
        use_ui_skills: bool,
        prompt: &str,
        out: Option<PathBuf>,
    ) -> Self {
        let mut prompt = TextArea::new(prompt.lines().map(str::to_owned).collect());
        prompt.set_cursor_line_style(Style::default());
        Self {
            picked: vec![false; pool.len()],
            pool,
            cursor: 0,
            focus: Focus::Models,
            prompt,
            judge,
            chosen_judge: None,
            llms,
            ui_skills,
            use_ui_skills,
            out,
            status: String::new(),
            run: None,
            past: vec![],
            quit: false,
        }
    }

    /// The judge for the next match: the user's choice, else the configured one.
    fn judge(&self) -> Judge {
        match self.chosen_judge {
            Some(i) => Judge::from(&self.pool[i]),
            None => self.judge.clone(),
        }
    }

    /// Whether model `index` is the judge.
    fn is_judge(&self, index: usize) -> bool {
        match self.chosen_judge {
            Some(i) => i == index,
            None => {
                let c = &self.pool[index];
                c.access == self.judge.access && same_model(&c.command, &self.judge.command)
            }
        }
    }

    /// Handle one key press.
    pub fn key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if let Some(run) = &mut self.run {
            if key.code == KeyCode::Esc && run.at_result() {
                self.past.extend(self.run.take().map(|run| run.summary()));
            } else if run.key(key) {
                self.quit = true;
            }
            return;
        }
        self.status.clear();
        if ctrl && key.code == KeyCode::Char('r') {
            if let Err(e) = self.start() {
                self.status = format!("{e:#}");
            }
            return;
        }
        if key.code == KeyCode::Tab {
            self.focus = match self.focus {
                Focus::Models => Focus::Prompt,
                Focus::Prompt => Focus::Models,
            };
            return;
        }
        let last = self.pool.len().saturating_sub(1);
        match (self.focus, key.code) {
            (Focus::Prompt, KeyCode::Esc) => self.focus = Focus::Models,
            (Focus::Prompt, _) => {
                self.prompt.input(key);
            }
            (_, KeyCode::Char('q')) => self.quit = true,
            (_, KeyCode::Up | KeyCode::Home) if shifted(&key) || key.code == KeyCode::Home => {
                self.cursor = 0
            }
            (_, KeyCode::Down | KeyCode::End) if shifted(&key) || key.code == KeyCode::End => {
                self.cursor = last
            }
            (_, KeyCode::Up | KeyCode::Char('k')) => self.cursor = self.cursor.saturating_sub(1),
            (_, KeyCode::Down | KeyCode::Char('j')) => self.cursor = (self.cursor + 1).min(last),
            (_, KeyCode::Char(' ')) => {
                if let Some(p) = self.picked.get_mut(self.cursor) {
                    *p = !*p;
                }
            }
            // On the judge itself, Enter goes back to the configured judge.
            (_, KeyCode::Enter) if self.cursor < self.pool.len() => {
                self.chosen_judge = (!self.is_judge(self.cursor)).then_some(self.cursor);
            }
            (_, KeyCode::Char('u')) => self.use_ui_skills = !self.use_ui_skills,
            _ => {}
        }
    }

    /// What Ctrl+R will do, or what is still missing before it can.
    fn plan(&self) -> Line<'static> {
        let limits: Vec<u64> = self
            .pool
            .iter()
            .zip(&self.picked)
            .filter(|(_, picked)| **picked)
            .map(|(c, _)| c.timeout_secs)
            .collect();
        let mut steps = vec![];
        if limits.len() < 2 {
            steps.push("pick 2 or more models (Space)");
        }
        if self.prompt.lines().iter().all(|l| l.trim().is_empty()) {
            steps.push("write a task (Tab)");
        }
        if !steps.is_empty() {
            return format!("To start: {}, then press Ctrl+R", steps.join(", "))
                .cyan()
                .into();
        }
        let (min, max) = limits
            .iter()
            .fold((u64::MAX, 0), |(lo, hi), &l| (lo.min(l), hi.max(l)));
        let limit = if min == max {
            format!("{max}s")
        } else {
            format!("{min}-{max}s")
        };
        format!(
            "Ctrl+R starts: {} competitors · {limit} each · judge {}",
            limits.len(),
            self.judge().name
        )
        .green()
        .into()
    }

    /// Start the match with the picked models and the edited prompt.
    fn start(&mut self) -> Result<()> {
        let competitors: Vec<Competitor> = self
            .pool
            .iter()
            .zip(&self.picked)
            .filter(|(_, picked)| **picked)
            .map(|(c, _)| c.clone())
            .collect();
        anyhow::ensure!(competitors.len() >= 2, "pick at least two models (Space)");
        let task = self.prompt.lines().join("\n");
        anyhow::ensure!(!task.trim().is_empty(), "the prompt is empty (Tab to edit)");
        let out = match &self.out {
            // A match left with Esc has filled `--out`; the next goes beside it.
            Some(out) if !self.past.is_empty() => unused(out),
            Some(out) => out.clone(),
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

        let mut rows: Vec<Row> = competitors
            .iter()
            .map(|c| Row::new(&c.name, Some(c.timeout_secs)))
            .collect();
        let judge = self.judge();
        rows.push(Row::new(&format!("judge: {}", judge.name), None));
        let (events, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let game = Match {
            competitors,
            judge,
            llms: self.llms.clone(),
            task,
            skills: if self.use_ui_skills {
                self.ui_skills.clone()
            } else {
                vec![]
            },
            out: out.clone(),
            events,
            cancel: cancel.clone(),
        };
        self.run = Some(Run {
            task: game.task.clone(),
            out,
            rows,
            events: rx,
            cancel,
            thread: Some(thread::spawn(move || game.run())),
            result: None,
            cursor: 0,
            overlay: None,
            save: None,
            notice: None,
            confirm_quit: false,
        });
        Ok(())
    }

    /// Apply progress from the match thread.
    pub fn tick(&mut self) {
        if let Some(run) = &mut self.run {
            run.tick();
        }
    }

    /// Stop a running match and wait for its agents to be killed.
    pub fn shutdown(&mut self) {
        if let Some(run) = &mut self.run {
            run.cancel.store(true, Ordering::Relaxed);
            if let Some(thread) = run.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// Every match's result and folder, for the terminal after the UI closes.
    pub fn summary(&self) -> Option<String> {
        let mut all = self.past.clone();
        all.extend(self.run.as_ref().map(Run::summary));
        (!all.is_empty()).then(|| all.join("\n"))
    }

    pub fn render(&self, frame: &mut Frame) {
        match &self.run {
            Some(run) => run.render(frame),
            None => self.render_setup(frame),
        }
    }

    fn render_setup(&self, frame: &mut Frame) {
        let [main, plan, info, help] = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
                .areas(main);
        let [judge_area, models] =
            Layout::vertical([Constraint::Length(3), Constraint::Min(3)]).areas(left);

        let judge_style = Style::default().fg(Color::Yellow).bold();
        let source = match self.chosen_judge {
            Some(_) => "your choice",
            None => "from config",
        };
        let judge = self.judge();
        frame.render_widget(
            Paragraph::new(format!("{} ({})", judge.name, judge.access.as_str()))
                .style(judge_style)
                .block(Block::bordered().title(format!(" Judge ({source}) "))),
            judge_area,
        );

        let picked = self.picked.iter().filter(|p| **p).count();
        let items: Vec<ListItem> = self
            .pool
            .iter()
            .zip(&self.picked)
            .enumerate()
            .map(|(i, (c, p))| {
                let mark = if *p { "[x]" } else { "[ ]" };
                let model = format!("{} ({})", c.name, c.access.as_str());
                if self.is_judge(i) {
                    ListItem::new(format!("{mark} JUDGE {model}")).style(judge_style)
                } else {
                    ListItem::new(format!("{mark} {model}"))
                }
            })
            .collect();
        let list = List::new(items)
            .block(focus_block(
                format!(" Models ({picked} picked) "),
                self.focus == Focus::Models,
            ))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default().with_selected(Some(self.cursor));
        frame.render_stateful_widget(list, models, &mut state);

        let mut prompt = self.prompt.clone();
        prompt.set_block(focus_block(
            " Prompt ".to_owned(),
            self.focus == Focus::Prompt,
        ));
        frame.render_widget(&prompt, right);

        // Every agent runs headless: nothing it does can stop to ask the user.
        let warning = "No permission prompts: agents and judge can edit files and run commands";
        frame.render_widget(
            Paragraph::new(vec![self.plan(), warning.yellow().into()]),
            plan,
        );

        let skills = if self.use_ui_skills {
            self.ui_skills.join(", ")
        } else {
            "off".to_owned()
        };
        let info_line = Line::from(vec![
            format!("UI skills: {skills}   ").into(),
            self.status.clone().red(),
        ]);
        frame.render_widget(Paragraph::new(info_line), info);
        let keys = match self.focus {
            Focus::Models => {
                "Space pick  Enter judge  ↑↓/⇧↑↓ move  u skills  Tab prompt  Ctrl+R run  q quit"
            }
            Focus::Prompt => {
                "Edit the prompt  Ctrl+A/E line start/end  Esc/Tab models  Ctrl+R run  Ctrl+C quit"
            }
        };
        frame.render_widget(Paragraph::new(keys).dim(), help);
    }
}

/// `base`, or the first of `base-2`, `base-3`, … if it exists.
fn unused(base: &Path) -> PathBuf {
    std::iter::once(base.to_owned())
        .chain((2..).map(|n| PathBuf::from(format!("{}-{n}", base.display()))))
        .find(|p| !p.exists())
        .unwrap_or_else(|| base.to_owned())
}

fn focus_block(title: String, focused: bool) -> Block<'static> {
    let block = Block::bordered().title(title);
    if focused {
        block.border_style(Style::default().fg(Color::Cyan))
    } else {
        block
    }
}

impl Row {
    fn new(name: &str, limit: Option<u64>) -> Self {
        Self {
            name: name.to_owned(),
            limit,
            log: None,
            started: None,
            ended: None,
            empty: false,
            check: Check::NotYet,
            expanded: false,
        }
    }

    fn status(&self) -> Span<'static> {
        let secs = |d: Duration| d.as_secs();
        let files = if self.empty { ", no files" } else { "" };
        match (self.started, self.ended) {
            (_, Some((finish, took))) => match finish {
                Finish::Completed if self.empty => {
                    format!("completed {}s{files}", secs(took)).yellow()
                }
                Finish::Completed => format!("completed {}s", secs(took)).green(),
                Finish::Failed => format!("failed {}s{files}", secs(took)).red(),
                Finish::TimedOut => format!("timed out {}s{files}", secs(took)).magenta(),
                Finish::Cancelled => "cancelled".dark_gray(),
            },
            (Some(start), None) => match self.limit {
                Some(limit) => format!("running {}s / {limit}s", secs(start.elapsed())).yellow(),
                None => format!("judging {}s", secs(start.elapsed())).yellow(),
            },
            (None, None) => match self.check {
                Check::NotYet => "waiting".dark_gray(),
                Check::Checking => "checking…".yellow(),
                Check::Passed => "ready".green(),
                Check::Failed => "check failed".red(),
            },
        }
    }

    /// The row's output so far, cleaned for display.
    fn output(&self) -> Vec<String> {
        self.log
            .as_ref()
            .and_then(|log| fs::read(log).ok())
            // shortcut: rereads the whole log each frame; tail the file if logs grow to many MB.
            .map(|bytes| clean_log(&String::from_utf8_lossy(&bytes)))
            .unwrap_or_default()
    }
}

impl Run {
    /// Row `index` as the judge's verdict calls it: competitors get their entry label.
    fn title(&self, index: usize) -> String {
        let name = &self.rows[index].name;
        if index + 1 == self.rows.len() {
            name.clone()
        } else {
            format!("entry-{} {name}", index + 1)
        }
    }

    /// The result and its folder.
    fn summary(&self) -> String {
        let result = match &self.result {
            Some(Ok(o)) => o.headline(),
            Some(Err(e)) => format!("Error: {e}"),
            None => "Cancelled".to_owned(),
        };
        format!("{result}\nResults: {}", self.out.display())
    }

    /// Whether the match is over and nothing is open on top of it.
    fn at_result(&self) -> bool {
        self.result.is_some() && self.overlay.is_none() && self.save.is_none()
    }

    /// Handle a key; returns true to quit.
    fn key(&mut self, key: KeyEvent) -> bool {
        if let Some(input) = &mut self.save {
            match key.code {
                KeyCode::Esc => self.save = None,
                KeyCode::Enter => {
                    let dest = PathBuf::from(input.lines().concat().trim());
                    self.save = None;
                    self.notice = Some(self.save_to(&dest));
                }
                _ => {
                    input.input(key);
                }
            }
            return false;
        }
        self.notice = None;
        if std::mem::take(&mut self.confirm_quit) && self.result.is_none() {
            return key.code == KeyCode::Char('y');
        }
        if key.code == KeyCode::Char('s') && self.overlay.is_none() {
            self.open_save();
            return false;
        }
        if let Some(overlay) = &mut self.overlay {
            let top = Overlay {
                scroll: 0,
                follow: false,
            };
            match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => self.overlay = None,
                KeyCode::Up if shifted(&key) => *overlay = top,
                KeyCode::Down if shifted(&key) => overlay.follow = true,
                KeyCode::Up | KeyCode::Char('k') => overlay.scroll_by(-1),
                KeyCode::Down | KeyCode::Char('j') => overlay.scroll_by(1),
                KeyCode::Left | KeyCode::PageUp | KeyCode::Char('b') => overlay.scroll_by(-PAGE),
                KeyCode::Right | KeyCode::PageDown | KeyCode::Char(' ') => overlay.scroll_by(PAGE),
                KeyCode::Home | KeyCode::Char('g') => *overlay = top,
                KeyCode::End | KeyCode::Char('G') => overlay.follow = true,
                _ => {}
            }
            return false;
        }
        let last = self.rows.len() - 1;
        let row = &mut self.rows[self.cursor];
        match key.code {
            KeyCode::Char('q') if self.result.is_none() => self.confirm_quit = true,
            KeyCode::Char('q') => return true,
            KeyCode::Up if shifted(&key) => self.cursor = 0,
            KeyCode::Down if shifted(&key) => self.cursor = last,
            KeyCode::Up | KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.cursor = (self.cursor + 1).min(self.rows.len() - 1);
            }
            KeyCode::Char(' ') => row.expanded = !row.expanded,
            KeyCode::Right | KeyCode::Char('l') => row.expanded = true,
            KeyCode::Left | KeyCode::Char('h') => row.expanded = false,
            KeyCode::Char('a') => {
                let expand = !self.rows.iter().all(|r| r.expanded);
                self.rows.iter_mut().for_each(|r| r.expanded = expand);
            }
            KeyCode::Enter => {
                self.overlay = Some(Overlay {
                    scroll: 0,
                    follow: true,
                })
            }
            _ => {}
        }
        false
    }

    /// Start editing where to save, defaulting to a new folder under results/.
    fn open_save(&mut self) {
        if self.result.is_none() {
            self.notice = Some(Err("wait for the match to finish, then press s".to_owned()));
            return;
        }
        let title = self
            .task
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("match");
        let base = format!(
            "results/{}",
            slug(&title.to_lowercase())
                .chars()
                .take(48)
                .collect::<String>()
        );
        let dest = unused(Path::new(&base));
        let mut input = TextArea::new(vec![dest.display().to_string()]);
        input.move_cursor(CursorMove::End);
        input.set_cursor_line_style(Style::default());
        input.set_block(focus_block(
            " Save results to (Enter save · Esc cancel) ".to_owned(),
            true,
        ));
        self.save = Some(input);
    }

    /// Copy every competitor that ran into `dest`, named by model.
    fn save_to(&self, dest: &Path) -> Result<String, String> {
        let competitors = &self.rows[..self.rows.len() - 1];
        let entries: Vec<Entry> = competitors
            .iter()
            .enumerate()
            .filter(|(_, row)| row.started.is_some())
            .map(|(i, row)| Entry {
                label: format!("entry-{}", i + 1),
                name: row.name.clone(),
                finish: row.ended.map_or(Finish::Failed, |(finish, _)| finish),
            })
            .collect();
        if entries.is_empty() {
            return Err("nothing to save: no model ran".to_owned());
        }
        if dest.as_os_str().is_empty() {
            return Err("no folder given".to_owned());
        }
        let winner = match &self.result {
            Some(Ok(outcome)) => outcome.winner.as_deref(),
            _ => None,
        };
        export(&self.out, &self.task, &entries, winner, dest)
            .map(|()| format!("Saved {} entries to {}", entries.len(), dest.display()))
            .map_err(|e| format!("{e:#}"))
    }

    fn tick(&mut self) {
        let judge = self.rows.len() - 1;
        for event in self.events.try_iter() {
            match event {
                MatchEvent::Checking { index, log } => {
                    self.rows[index].log = Some(log);
                    self.rows[index].check = Check::Checking;
                }
                MatchEvent::Checked { index, error } => {
                    self.rows[index].check = if error.is_none() {
                        Check::Passed
                    } else {
                        Check::Failed
                    };
                }
                MatchEvent::Started { index, log } => {
                    self.rows[index].log = Some(log);
                    self.rows[index].started = Some(Instant::now());
                }
                MatchEvent::Finished {
                    index,
                    finish,
                    empty,
                } => {
                    let row = &mut self.rows[index];
                    row.empty = empty;
                    row.ended =
                        Some((finish, row.started.map(|s| s.elapsed()).unwrap_or_default()));
                }
                MatchEvent::Judging { log } => {
                    self.rows[judge].log = Some(log);
                    self.rows[judge].started = Some(Instant::now());
                }
            }
        }
        if self.thread.as_ref().is_some_and(|t| t.is_finished()) {
            let result = match self.thread.take().map(JoinHandle::join) {
                Some(Ok(result)) => result.map_err(|e| format!("{e:#}")),
                _ => Err("match thread panicked".to_owned()),
            };
            let row = &mut self.rows[judge];
            if let (Some(start), None) = (row.started, row.ended) {
                let finish = if result.is_ok() {
                    Finish::Completed
                } else {
                    Finish::Failed
                };
                row.ended = Some((finish, start.elapsed()));
            }
            self.result = Some(result);
        }
    }

    fn render(&self, frame: &mut Frame) {
        let [title, body, help] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        let headline = match &self.result {
            None => format!("Match running → {}", self.out.display()).yellow(),
            Some(Ok(o)) if o.winner.is_some() => {
                format!("{}   → {}", o.headline(), self.out.display())
                    .green()
                    .bold()
            }
            Some(Ok(o)) => format!("{} (Enter on a row says why)", o.headline()).yellow(),
            Some(Err(e)) => format!("Error: {e}").red(),
        };
        frame.render_widget(Paragraph::new(headline), title);

        let width = usize::from(body.width.saturating_sub(6)).max(1);
        let mut lines: Vec<Line> = Vec::new();
        let mut cursor_end = 0;
        for (i, row) in self.rows.iter().enumerate() {
            let arrow = if row.expanded { "▾" } else { "▸" };
            let mut header = Line::from(vec![
                format!("{arrow} {:<52} ", self.title(i)).into(),
                row.status(),
            ]);
            if i == self.cursor {
                header = header.reversed();
            }
            lines.push(header);
            if row.expanded {
                let output = wrap(&row.output(), width);
                let tail = &output[output.len().saturating_sub(TAIL_LINES)..];
                if tail.is_empty() {
                    lines.push("    │ (no output yet)".dark_gray().into());
                }
                lines.extend(tail.iter().map(|l| Line::from(format!("    │ {l}")).dim()));
            }
            if i == self.cursor {
                cursor_end = lines.len();
            }
        }
        let scroll = cursor_end.saturating_sub(usize::from(body.height));
        frame.render_widget(
            Paragraph::new(lines).scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0)),
            body,
        );

        let keys = if self.overlay.is_some() {
            "↑↓ line  ←→ or b/Space page  ⇧↑ top  ⇧↓ end (follow)  Esc close"
        } else if self.result.is_some() {
            "↑↓/⇧↑↓ move  ←→/Space fold  a all  Enter output  s save  Esc setup  q quit"
        } else {
            "↑↓ move  ⇧↑⇧↓ first/last  ←→ fold  Space toggle  a all  Enter full output  q quit"
        };
        let footer = match &self.notice {
            _ if self.confirm_quit && self.result.is_none() => {
                Paragraph::new("Stop all models and quit?  y stop and quit  any other key continue")
                    .yellow()
                    .bold()
            }
            Some(Ok(msg)) => Paragraph::new(msg.clone().green()),
            Some(Err(msg)) => Paragraph::new(msg.clone().red()),
            None => Paragraph::new(keys).dim(),
        };
        frame.render_widget(footer, help);

        if let Some(overlay) = &self.overlay {
            self.render_overlay(frame, overlay, body);
        }
        if let Some(input) = &self.save {
            let area = Rect {
                y: help.y.saturating_sub(3),
                height: 3,
                ..help
            };
            frame.render_widget(Clear, area);
            frame.render_widget(input, area);
        }
    }

    fn render_overlay(&self, frame: &mut Frame, overlay: &Overlay, area: Rect) {
        let row = &self.rows[self.cursor];
        let area = area.inner(ratatui::layout::Margin::new(2, 1));
        // The overlay hides the rows, so the verdict needs its own key to the entry labels.
        let judge = self.rows.len() - 1;
        let mut text: Vec<Line> = if self.cursor == judge {
            (0..judge)
                .map(|i| Line::from(self.title(i)).cyan())
                .collect()
        } else {
            vec![]
        };
        let inner_height = usize::from(area.height.saturating_sub(2)).saturating_sub(text.len());
        let lines = wrap(
            &row.output(),
            usize::from(area.width.saturating_sub(2)).max(1),
        );
        let max_scroll = lines.len().saturating_sub(inner_height);
        let scroll = if overlay.follow {
            max_scroll
        } else {
            overlay.scroll.min(max_scroll)
        };
        text.extend(
            lines[scroll..]
                .iter()
                .take(inner_height)
                .map(|l| Line::from(l.as_str())),
        );
        let block = Block::bordered()
            .title(format!(" {} ", self.title(self.cursor)))
            .title_bottom(format!(
                " {}/{} ",
                (scroll + inner_height).min(lines.len()),
                lines.len()
            ))
            .border_style(Style::default().fg(Color::Cyan));
        frame.render_widget(Clear, area);
        frame.render_widget(Paragraph::new(text).block(block), area);
    }
}

impl Overlay {
    fn scroll_by(&mut self, delta: isize) {
        // Leaving follow mode starts from the end, where the view was.
        if self.follow {
            self.scroll = usize::MAX / 2;
            self.follow = false;
        }
        self.scroll = self.scroll.saturating_add_signed(delta);
    }
}

/// Log text as display lines: ANSI escapes removed, carriage-return redraws
/// collapsed to their final state, tabs expanded.
pub fn clean_log(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| {
            let line = line.rsplit('\r').find(|s| !s.is_empty()).unwrap_or("");
            let mut out = String::with_capacity(line.len());
            let mut chars = line.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\x1b' => match chars.next() {
                        // CSI: parameters, then one final byte in @..=~.
                        Some('[') => {
                            for c in chars.by_ref() {
                                if ('@'..='~').contains(&c) {
                                    break;
                                }
                            }
                        }
                        // OSC: ends at BEL or ESC \.
                        Some(']') => {
                            for c in chars.by_ref() {
                                if c == '\x07' || c == '\\' {
                                    break;
                                }
                            }
                        }
                        _ => {}
                    },
                    '\t' => out.push_str("    "),
                    c if c.is_control() => {}
                    c => out.push(c),
                }
            }
            out
        })
        .collect()
}

/// Break lines into chunks of at most `width` characters.
// shortcut: counts chars, not display cells; wide CJK/emoji lines can overflow by a few cells.
pub fn wrap(lines: &[String], width: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            out.push(String::new());
        }
        out.extend(chars.chunks(width).map(|c| c.iter().collect()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm_cagematch::Access;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyEvent;

    fn press(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn ctrl(app: &mut App, c: char) {
        app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    fn screen(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buffer = terminal.backend().buffer();
        buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Stand-in agents answer the preflight question, then run `script` for the match.
    const ANSWER: &str = "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; ";

    fn sh(name: &str, script: &str) -> Competitor {
        Competitor {
            name: name.to_owned(),
            command: vec!["sh".into(), "-c".into(), format!("{ANSWER}{script}")],
            timeout_secs: 60,
            access: Access::Custom,
        }
    }

    fn app(pool: Vec<Competitor>, judge_script: &str, out: PathBuf) -> App {
        let judge = Judge {
            name: "judge".to_owned(),
            command: vec!["sh".into(), "-c".into(), format!("{ANSWER}{judge_script}")],
            access: Access::Custom,
        };
        App::new(
            pool,
            judge,
            LlmConfig::parse(r#"{"providers": {}}"#.to_owned()).unwrap(),
            vec!["hallmark".into()],
            false,
            "do it",
            Some(out),
        )
    }

    fn wait_done(app: &mut App) {
        let start = Instant::now();
        while app.run.as_ref().is_none_or(|r| r.result.is_none()) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "match never finished"
            );
            app.tick();
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn clean_log_strips_escapes_and_redraws() {
        let log = "\x1b[91m\x1b[1mError: \x1b[0mbad\nspin 1\rspin 2\r\n\x1b]0;title\x07ok\ta";
        assert_eq!(clean_log(log), ["Error: bad", "spin 2", "ok    a"]);
    }

    #[test]
    fn wrap_splits_long_lines_and_keeps_blank_ones() {
        let lines = ["abcdef".to_owned(), String::new(), "xy".to_owned()];
        assert_eq!(wrap(&lines, 4), ["abcd", "ef", "", "xy"]);
    }

    #[test]
    fn setup_picks_models_edits_prompt_and_validates() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app(
            vec![sh("alpha", "true"), sh("beta", "true"), sh("gamma", "true")],
            "echo judging",
            tmp.path().join("run"),
        );
        let s = screen(&app);
        assert!(s.contains("[ ] alpha") && s.contains("[ ] gamma") && s.contains("do it"));

        press(&mut app, KeyCode::Char(' '));
        ctrl(&mut app, 'r');
        assert!(app.run.is_none());
        assert!(screen(&app).contains("pick at least two models"));

        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.picked, [true, false, true]);
        press(&mut app, KeyCode::Char('u'));
        assert!(screen(&app).contains("UI skills: hallmark"));

        // Typing in the prompt pane does not toggle models.
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Char('!'));
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.prompt.lines(), ["do it! "]);
        assert_eq!(app.picked, [true, false, true]);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.focus, Focus::Models);
    }

    #[test]
    fn setup_says_what_is_missing_then_what_ctrl_r_will_do() {
        let tmp = tempfile::tempdir().unwrap();
        let mut slow = sh("beta", "true");
        slow.timeout_secs = 90;
        let mut app = app(
            vec![sh("alpha", "true"), sh("gamma", "true"), slow],
            "true",
            tmp.path().join("run"),
        );
        app.prompt = TextArea::default();
        let s = screen(&app);
        assert!(
            s.contains("To start: pick 2 or more models (Space), write a task (Tab), then press"),
            "{s}"
        );
        assert!(s.contains("No permission prompts"), "{s}");

        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        assert!(screen(&app).contains("To start: write a task (Tab), then press"));
        ctrl(&mut app, 'r');
        assert!(screen(&app).contains("the prompt is empty"));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('x'));
        let s = screen(&app);
        assert!(
            s.contains("Ctrl+R starts: 2 competitors · 60s each · judge judge"),
            "{s}"
        );
        assert!(!s.contains("the prompt is empty"), "fixed errors go: {s}");

        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        assert!(screen(&app).contains("3 competitors · 60-90s each"));
    }

    /// The screen line of the Models list that shows `name`.
    fn model_line(app: &App, name: &str) -> String {
        screen(app)
            .lines()
            .find(|l| l.contains("[ ]") && l.contains(name))
            .unwrap_or_else(|| panic!("no row for {name}"))
            .to_owned()
    }

    #[test]
    fn setup_shows_the_configured_judge_and_marks_its_model() {
        let tmp = tempfile::tempdir().unwrap();
        let llms = r#"{"providers": {"p": {
            "settings": {"baseURL": "http://10.0.0.9:1/v1"}, "models": {"x": {}, "y": {}}}}}"#;
        let pool = LlmConfig::parse(llms.to_owned()).unwrap().models;
        let mut app = app(pool, "true", tmp.path().join("run"));
        let s = screen(&app);
        assert!(s.contains("Judge (from config)"), "{s}");
        assert!(!s.contains("JUDGE"), "the judge is not in the list: {s}");

        // Same program and model, other flags: still the same model.
        app.judge = Judge {
            name: "my-judge".to_owned(),
            command: ["opencode", "run", "-m", "p/y"].map(str::to_owned).to_vec(),
            access: Access::Network,
        };
        assert!(screen(&app).contains("my-judge"));
        assert!(model_line(&app, "p/y").contains("JUDGE"));
        assert!(!model_line(&app, "p/x").contains("JUDGE"));
        assert!(model_line(&app, "p/x").contains("p/x (network)"));
        assert!(screen(&app).contains("my-judge (network)"));

        // The same command on an API key is not the subscription's judge.
        app.judge.access = Access::Subscription;
        assert!(!model_line(&app, "p/y").contains("JUDGE"));
    }

    #[test]
    fn enter_overrides_the_judge_and_enter_again_restores_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app(
            vec![
                sh("alpha", "true"),
                sh("beta", "true"),
                sh("gamma", "echo 'WINNER: entry-2'"),
            ],
            "echo 'WINNER: entry-1'",
            tmp.path().join("run"),
        );
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);

        press(&mut app, KeyCode::Enter);
        assert!(screen(&app).contains("Judge (your choice)"));
        assert!(model_line(&app, "gamma").contains("JUDGE"));
        assert_eq!(app.picked, [true, true, false], "judging is not competing");

        press(&mut app, KeyCode::Enter);
        assert!(screen(&app).contains("Judge (from config)"));
        assert!(!model_line(&app, "gamma").contains("JUDGE"));

        press(&mut app, KeyCode::Enter);
        ctrl(&mut app, 'r');
        assert!(screen(&app).contains("judge: gamma"), "{}", screen(&app));
        wait_done(&mut app);
        let s = screen(&app);
        assert!(s.contains("Winner: beta"), "gamma's verdict counts: {s}");
    }

    #[test]
    fn match_shows_progress_accordion_and_overlay() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app(
            vec![
                sh(
                    "alpha",
                    "echo alpha says hi; printf '%s' \"$p\" > prompt.txt",
                ),
                sh("beta", "echo beta fails; exit 1"),
            ],
            "echo verdict text; echo 'WINNER: entry-1'",
            tmp.path().join("run"),
        );
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        ctrl(&mut app, 'r');
        assert!(app.run.is_some(), "{}", app.status);
        assert!(screen(&app).contains("Match running"));

        wait_done(&mut app);
        let s = screen(&app);
        assert!(s.contains("Winner: alpha"), "{s}");
        assert!(s.contains("completed") && s.contains("failed"), "{s}");
        assert!(!s.contains("alpha says hi"), "collapsed rows hide output");

        press(&mut app, KeyCode::Char('a'));
        let s = screen(&app);
        assert!(
            s.contains("alpha says hi") && s.contains("beta fails"),
            "{s}"
        );
        assert!(
            s.contains("WINNER: entry-1"),
            "judge row shows the verdict: {s}"
        );

        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(screen(&app).contains("beta fails"));
        press(&mut app, KeyCode::Esc);
        assert!(app.run.as_ref().unwrap().overlay.is_none());

        let prompt = fs::read_to_string(tmp.path().join("run/arena/entry-1/prompt.txt")).unwrap();
        assert!(prompt.starts_with("do it"));
        press(&mut app, KeyCode::Char('q'));
        assert!(app.quit);
        assert!(app.summary().unwrap().contains("Winner: alpha"));
    }

    #[test]
    fn rows_carry_entry_labels_and_say_when_a_model_left_no_files() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app(
            vec![sh("alpha", "echo x > x.txt"), sh("beta", "true")],
            "seq 1 100; echo 'WINNER: entry-1'",
            tmp.path().join("run"),
        );
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        ctrl(&mut app, 'r');
        wait_done(&mut app);

        let s = screen(&app);
        let row = |name: &str| s.lines().find(|l| l.contains(name)).unwrap();
        assert!(!row("entry-1 alpha").contains("no files"), "{s}");
        assert!(
            row("entry-2 beta").contains("completed 0s, no files"),
            "{s}"
        );
        assert!(!row("judge: judge").contains("no files"), "{s}");

        // The verdict names entries, so its overlay shows whose they are, even scrolled.
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        let s = screen(&app);
        assert!(
            s.contains("│entry-1 alpha") && s.contains("│entry-2 beta"),
            "{s}"
        );
        assert!(s.contains("│WINNER: entry-1"), "the end is in view: {s}");
    }

    #[test]
    fn esc_returns_from_a_finished_match_to_setup_for_another() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app(
            vec![sh("alpha", "sleep 0.3"), sh("beta", "true")],
            "echo 'WINNER: entry-1'",
            tmp.path().join("run"),
        );
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        ctrl(&mut app, 'r');
        press(&mut app, KeyCode::Esc);
        assert!(app.run.is_some(), "Esc does not leave a running match");
        wait_done(&mut app);

        // Esc first closes whatever is open on top of the result.
        for open in [KeyCode::Enter, KeyCode::Char('s')] {
            press(&mut app, open);
            press(&mut app, KeyCode::Esc);
            assert!(app.run.is_some());
        }
        press(&mut app, KeyCode::Esc);
        assert!(app.run.is_none());
        assert_eq!(app.picked, [true, true]);
        assert_eq!(app.prompt.lines(), ["do it"]);

        // The first match filled the output folder; the second gets its own.
        ctrl(&mut app, 'r');
        assert!(app.run.is_some(), "{}", app.status);
        wait_done(&mut app);
        assert!(tmp.path().join("run/verdict.md").exists());
        assert!(tmp.path().join("run-2/verdict.md").exists());
        let summary = app.summary().unwrap();
        assert_eq!(summary.matches("Winner: alpha").count(), 2, "{summary}");
    }

    #[test]
    fn no_winner_is_shown_when_every_model_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app(
            vec![sh("alpha", "exit 1"), sh("beta", "exit 1")],
            "echo 'WINNER: entry-1'",
            tmp.path().join("run"),
        );
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        ctrl(&mut app, 'r');
        wait_done(&mut app);
        let s = screen(&app);
        assert!(s.contains("No winner: every model failed"), "{s}");
        assert!(!s.contains("Winner: alpha"), "{s}");
        let summary = app.summary().unwrap();
        assert!(summary.starts_with("No winner: every model failed"));
    }

    #[test]
    fn a_quit_question_left_open_goes_away_when_the_match_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app(
            vec![sh("alpha", "sleep 0.3"), sh("beta", "true")],
            "echo 'WINNER: entry-1'",
            tmp.path().join("run"),
        );
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        ctrl(&mut app, 'r');
        press(&mut app, KeyCode::Char('q'));
        wait_done(&mut app);
        assert!(!screen(&app).contains("Stop all models"));
        press(&mut app, KeyCode::Char('q'));
        assert!(app.quit, "a finished match quits without asking");
    }

    #[test]
    fn failed_preflight_shows_on_its_row_and_stops_the_match() {
        let tmp = tempfile::tempdir().unwrap();
        let wrong = Competitor {
            name: "wrong".to_owned(),
            command: vec!["sh".into(), "-c".into(), "echo London".into()],
            timeout_secs: 60,
            access: Access::Custom,
        };
        let mut app = app(
            vec![sh("right", "echo should-not-run > ran.txt"), wrong],
            "true",
            tmp.path().join("run"),
        );
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        ctrl(&mut app, 'r');
        wait_done(&mut app);

        let s = screen(&app);
        assert!(
            s.contains("preflight failed; wrong: answer to the test prompt"),
            "{s}"
        );
        assert!(s.contains("ready") && s.contains("check failed"), "{s}");
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        assert!(
            screen(&app).contains("London"),
            "the failed check's output is shown"
        );
        assert!(
            !tmp.path().join("run/arena/entry-1").exists(),
            "no competitor ran"
        );
    }

    #[test]
    fn arrow_keys_reach_every_scroll_position_without_home_end_or_page_keys() {
        let shift = |app: &mut App, code| app.key(KeyEvent::new(code, KeyModifiers::SHIFT));
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app(
            vec![sh("a", "seq 1 300"), sh("b", "true"), sh("c", "true")],
            "echo 'WINNER: entry-1'",
            tmp.path().join("run"),
        );
        shift(&mut app, KeyCode::Down);
        assert_eq!(app.cursor, 2, "Shift+Down jumps to the last model");
        shift(&mut app, KeyCode::Up);
        assert_eq!(app.cursor, 0, "Shift+Up jumps to the first model");
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        ctrl(&mut app, 'r');
        wait_done(&mut app);

        shift(&mut app, KeyCode::Down);
        assert_eq!(
            app.run.as_ref().unwrap().cursor,
            2,
            "Shift+Down jumps to the judge row"
        );
        shift(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Enter);
        let pos = |app: &App| {
            let o = app.run.as_ref().unwrap().overlay.as_ref().unwrap();
            (o.scroll, o.follow)
        };
        assert!(pos(&app).1, "the overlay opens following the end");
        shift(&mut app, KeyCode::Up);
        assert_eq!(pos(&app), (0, false), "Shift+Up goes to the top");
        assert!(screen(&app).contains("│1 "), "{}", screen(&app));
        press(&mut app, KeyCode::Right);
        assert_eq!(pos(&app), (20, false), "→ pages down");
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(pos(&app), (40, false), "Space pages down");
        press(&mut app, KeyCode::Char('b'));
        press(&mut app, KeyCode::Left);
        assert_eq!(pos(&app), (0, false), "b and ← page up");
        press(&mut app, KeyCode::Down);
        assert_eq!(pos(&app), (1, false));
        shift(&mut app, KeyCode::Down);
        assert!(pos(&app).1, "Shift+Down returns to following the end");
        assert!(screen(&app).contains("300"));
    }

    #[test]
    fn s_saves_the_results_into_a_folder_named_by_the_user() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app(
            vec![
                sh("p/alpha:1", "echo alpha > out.txt"),
                sh("beta", "echo beta > out.txt"),
            ],
            "echo 'WINNER: entry-2'",
            tmp.path().join("run"),
        );
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        ctrl(&mut app, 'r');
        wait_done(&mut app);

        press(&mut app, KeyCode::Char('s'));
        let s = screen(&app);
        assert!(
            s.contains("Save results to") && s.contains("results/do-it"),
            "{s}"
        );
        ctrl(&mut app, 'j'); // delete to line start, then type our own folder
        let dest = tmp.path().join("saved");
        for c in dest.to_str().unwrap().chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);

        assert!(
            screen(&app).contains("Saved 2 entries to"),
            "{}",
            screen(&app)
        );
        assert_eq!(
            fs::read_to_string(dest.join("p-alpha-1/out.txt")).unwrap(),
            "alpha\n"
        );
        assert_eq!(
            fs::read_to_string(dest.join("beta/out.txt")).unwrap(),
            "beta\n"
        );
        let results = fs::read_to_string(dest.join("results.md")).unwrap();
        assert!(results.contains("Winner: beta"), "{results}");

        // Saving again to the same folder is refused, not overwritten.
        press(&mut app, KeyCode::Char('s'));
        ctrl(&mut app, 'j');
        for c in dest.to_str().unwrap().chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        assert!(screen(&app).contains("already exists and is not empty"));
        press(&mut app, KeyCode::Down);
        assert!(
            !screen(&app).contains("already exists"),
            "the notice clears on the next key"
        );
    }

    #[test]
    fn quitting_a_running_match_stops_its_models() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app(
            vec![sh("a", "sleep 30"), sh("b", "sleep 30")],
            "true",
            tmp.path().join("run"),
        );
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        ctrl(&mut app, 'r');
        let start = Instant::now();
        while !screen(&app).contains("running 0s / 60s") {
            assert!(start.elapsed() < Duration::from_secs(5), "{}", screen(&app));
            app.tick();
            thread::sleep(Duration::from_millis(20));
        }

        let start = Instant::now();
        press(&mut app, KeyCode::Char('q'));
        assert!(!app.quit);
        assert!(
            screen(&app).contains("Stop all models and quit?"),
            "{}",
            screen(&app)
        );
        // Only y quits: a second q, or any other key, keeps the match and does nothing else.
        for key in [KeyCode::Char('q'), KeyCode::Down] {
            press(&mut app, key);
            assert!(!app.quit);
            assert!(!screen(&app).contains("Stop all models"));
            assert_eq!(app.run.as_ref().unwrap().cursor, 0);
            press(&mut app, KeyCode::Char('q'));
        }
        press(&mut app, KeyCode::Char('y'));
        assert!(app.quit);
        app.shutdown();
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
