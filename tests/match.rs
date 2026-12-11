//! End-to-end matches with shell scripts standing in for LLMs.

use llm_cagematch::{Config, Event, Finish, LlmConfig, Match, Outcome};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const LLMS: &str = r#"{"providers": {}}"#;

/// Run a match with every configured competitor, ignoring progress events.
fn play(config: &Config, llms: &str, task: &str, skills: &[String], out: &Path) -> Outcome {
    Match {
        competitors: config.competitors.clone(),
        judge: config.judge.clone(),
        llms: LlmConfig::parse(llms.to_owned()).unwrap(),
        task: task.to_owned(),
        skills: skills.to_vec(),
        out: out.to_owned(),
        events: mpsc::channel().0,
        cancel: Arc::default(),
    }
    .run()
    .unwrap()
}

#[test]
fn runs_competitors_isolated_then_judges() {
    // Competitors record their cwd and prompt; the judge lists the arena.
    let config = Config::parse(
        r#"
        [[competitors]]
        name = "alpha"
        command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; pwd > cwd.txt; printf '%s' \"$p\" > prompt.txt"]
        [[competitors]]
        name = "beta"
        command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; pwd > cwd.txt; exit 3"]
        [judge]
        name = "judge"
        command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; ls; echo 'WINNER: entry-1'"]
        "#,
    )
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("run");

    let outcome = play(&config, LLMS, "- build a thing", &["hallmark".into()], &out);

    assert_eq!(outcome.winner.as_deref(), Some("alpha"));
    assert_eq!(outcome.entries[0].finish, Finish::Completed);
    assert_eq!(outcome.entries[1].finish, Finish::Failed);
    let arena = out.join("arena");
    for label in ["entry-1", "entry-2"] {
        let cwd = fs::read_to_string(arena.join(label).join("cwd.txt")).unwrap();
        assert!(
            !cwd.contains(out.to_str().unwrap()),
            "{label} worked inside out dir: {cwd}"
        );
    }
    let prompt = fs::read_to_string(arena.join("entry-1/prompt.txt")).unwrap();
    assert!(prompt.starts_with("- build a thing") && prompt.contains("hallmark"));
    let verdict = fs::read_to_string(&outcome.verdict_path).unwrap();
    assert!(verdict.contains("entry-1") && verdict.contains("entry-2"));
    assert!(!verdict.contains("alpha"), "judge must not see model names");
    assert!(out.join("logs/entry-2.log").exists());
}

#[test]
fn timed_out_competitor_is_stopped_and_its_partial_work_judged() {
    // "slow" writes partial work and times out; "fast" exits at once. Each leaves a
    // background child that would write late.txt after 2s if it were not killed.
    let config = Config::parse(
        r#"
        [[competitors]]
        name = "slow"
        timeout_secs = 1
        command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; echo draft > partial.txt; (sleep 2; touch late.txt) & sleep 30"]
        [[competitors]]
        name = "fast"
        command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; (sleep 2; touch late.txt) & exit 0"]
        [judge]
        name = "judge"
        command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; cat entry-1/partial.txt; echo 'WINNER: entry-1'"]
        "#,
    )
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("run");

    let start = Instant::now();
    let outcome = play(&config, LLMS, "task", &[], &out);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "took {:?}",
        start.elapsed()
    );
    assert_eq!(outcome.entries[0].finish, Finish::TimedOut);
    assert_eq!(
        outcome.winner.as_deref(),
        Some("slow"),
        "timed out is not disqualified"
    );
    assert!(
        fs::read_to_string(&outcome.verdict_path)
            .unwrap()
            .contains("draft")
    );

    std::thread::sleep(Duration::from_millis(2500));
    assert!(
        !out.join("arena/entry-1/late.txt").exists(),
        "child of timed-out agent survived"
    );
    assert!(
        !out.join("arena/entry-2/late.txt").exists(),
        "child of finished agent survived"
    );
}

#[test]
fn competitors_run_in_parallel() {
    let sleeper = r#"command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; sleep 1"]"#;
    let config = Config::parse(&format!(
        r#"
        [[competitors]]
        name = "a"
        {sleeper}
        [[competitors]]
        name = "b"
        {sleeper}
        [[competitors]]
        name = "c"
        {sleeper}
        [judge]
        name = "judge"
        command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; echo 'WINNER: entry-3'"]
        "#
    ))
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();

    let start = Instant::now();
    let outcome = play(&config, LLMS, "task", &[], &tmp.path().join("run"));
    // In series this would take at least 3s.
    assert!(
        start.elapsed() < Duration::from_millis(2500),
        "took {:?}",
        start.elapsed()
    );
    assert!(
        outcome
            .entries
            .iter()
            .all(|e| e.finish == Finish::Completed)
    );
    assert_eq!(outcome.winner.as_deref(), Some("c"));
}

#[test]
fn opencode_agents_get_llm_config_only_while_running() {
    use std::os::unix::fs::PermissionsExt;
    // A stand-in `opencode` that saves the project config it finds in its cwd.
    let tmp = tempfile::tempdir().unwrap();
    let opencode = tmp.path().join("bin/opencode");
    fs::create_dir_all(opencode.parent().unwrap()).unwrap();
    fs::write(
        &opencode,
        "#!/bin/sh\np=$(cat)\ncase \"$p\" in *capital*) echo Paris; exit 0;; esac\ncp opencode.json seen.json\n",
    )
    .unwrap();
    fs::set_permissions(&opencode, fs::Permissions::from_mode(0o755)).unwrap();
    let config = Config::parse(&format!(
        r#"
        [[competitors]]
        name = "oc"
        command = ["{oc}"]
        [[competitors]]
        name = "other"
        command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; ls -A > seen.txt"]
        [judge]
        name = "judge"
        command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; echo 'WINNER: entry-1'"]
        "#,
        oc = opencode.display()
    ))
    .unwrap();
    let out = tmp.path().join("run");
    let llms = r#"{"providers": {"x": {}}}"#;

    play(&config, llms, "task", &[], &out);

    let entry = out.join("arena/entry-1");
    assert_eq!(fs::read_to_string(entry.join("seen.json")).unwrap(), llms);
    assert!(
        !entry.join("opencode.json").exists(),
        "config left in the entry"
    );
    let other = fs::read_to_string(out.join("arena/entry-2/seen.txt")).unwrap();
    assert!(
        !other.contains("opencode.json"),
        "non-opencode agent got the config"
    );
}

#[test]
fn cancel_stops_agents_and_ends_match_with_events() {
    let config = Config::parse(
        r#"
        [[competitors]]
        name = "a"
        command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; sleep 30"]
        [[competitors]]
        name = "b"
        command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; sleep 30"]
        [judge]
        name = "judge"
        command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; echo 'WINNER: entry-1'"]
        "#,
    )
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let (events, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let game = Match {
        competitors: config.competitors.clone(),
        judge: config.judge.clone(),
        llms: LlmConfig::parse(LLMS.to_owned()).unwrap(),
        task: "task".to_owned(),
        skills: vec![],
        out: tmp.path().join("run"),
        events,
        cancel: cancel.clone(),
    };

    let start = Instant::now();
    let run = std::thread::spawn(move || game.run());
    // Preflight events come first; cancel once both competitors are running.
    let mut started = 0;
    while started < 2 {
        if matches!(rx.recv().unwrap(), Event::Started { .. }) {
            started += 1;
        }
    }
    cancel.store(true, Ordering::Relaxed);
    let err = run.join().unwrap().unwrap_err();

    assert!(err.to_string().contains("cancelled"), "{err:#}");
    assert!(start.elapsed() < Duration::from_secs(5));
    let finished: Vec<Event> = rx
        .try_iter()
        .filter(|e| !matches!(e, Event::Checking { .. } | Event::Checked { .. }))
        .collect();
    assert_eq!(finished.len(), 2, "no judge after cancel: {finished:?}");
    assert!(finished.iter().all(|e| matches!(
        e,
        Event::Finished {
            finish: Finish::Cancelled,
            ..
        }
    )));
}

#[test]
fn match_needs_two_competitors() {
    let config = Config::parse(
        r#"
        [[competitors]]
        name = "a"
        command = ["true"]
        [judge]
        name = "judge"
        command = ["true"]
        "#,
    )
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let game = Match {
        competitors: config.competitors.clone(),
        judge: config.judge.clone(),
        llms: LlmConfig::parse(LLMS.to_owned()).unwrap(),
        task: "task".to_owned(),
        skills: vec![],
        out: tmp.path().join("run"),
        events: mpsc::channel().0,
        cancel: Arc::default(),
    };
    assert!(game.run().unwrap_err().to_string().contains("two"));
}

/// A match whose agents and judge come from `toml`, with LLM config `llms`.
fn game(toml: &str, llms: &str, out: &Path) -> Match {
    let config = Config::parse(toml).unwrap();
    Match {
        competitors: config.competitors,
        judge: config.judge,
        llms: LlmConfig::parse(llms.to_owned()).unwrap(),
        task: "task".to_owned(),
        skills: vec![],
        out: out.to_owned(),
        events: mpsc::channel().0,
        cancel: Arc::default(),
    }
}

#[test]
fn preflight_failure_stops_the_match_before_any_competitor_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("run");
    let toml = r#"
        [[competitors]]
        name = "good"
        command = ["sh", "-c", "p=$(cat); case \"$p\" in *capital*) echo Paris; exit 0;; esac; touch ran"]
        [[competitors]]
        name = "wrong"
        command = ["sh", "-c", "echo London"]
        [judge]
        name = "broken-judge"
        command = ["sh", "-c", "exit 1"]
    "#;

    let err = game(toml, LLMS, &out).run().unwrap_err().to_string();

    assert!(
        err.contains("wrong: answer to the test prompt does not mention Paris"),
        "{err}"
    );
    assert!(
        err.contains("broken-judge: test prompt exited with an error"),
        "{err}"
    );
    assert!(!err.contains("good:"), "{err}");
    assert!(!out.join("arena/entry-1").exists(), "no competitor ran");
    let log = fs::read_to_string(out.join("logs/check-entry-2.log")).unwrap();
    assert!(
        log.contains("London") && log.contains("check failed"),
        "{log}"
    );
}

#[test]
fn preflight_tries_the_port_of_the_model_server() {
    // The command names provider p, whose server URL points at a closed local port.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let llms = format!(
        r#"{{"providers": {{"p": {{"settings": {{"baseURL": "http://127.0.0.1:{closed}/v1"}}, "models": {{"x": {{}}}}}}}}}}"#
    );
    let toml = r#"
        [[competitors]]
        name = "served"
        command = ["sh", "-c", "echo Paris", "--model", "p/x"]
        [[competitors]]
        name = "unserved"
        command = ["sh", "-c", "echo Paris"]
        [judge]
        name = "judge"
        command = ["sh", "-c", "echo Paris"]
    "#;
    let tmp = tempfile::tempdir().unwrap();

    let err = game(toml, &llms, &tmp.path().join("run"))
        .run()
        .unwrap_err()
        .to_string();

    assert_eq!(
        err,
        format!("preflight failed; served: port {closed} on 127.0.0.1 is not open")
    );
}

#[test]
fn a_missing_config_says_what_to_copy_and_which_flag_to_pass() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("gone");

    let e = Config::load(&path).unwrap_err().to_string();
    assert!(
        e.contains("copy cagematch.example.toml") && e.contains("--config FILE"),
        "{e}"
    );
    let e = LlmConfig::load(&path).unwrap_err().to_string();
    assert!(
        e.contains("copy llms.json") && e.contains("--llms FILE"),
        "{e}"
    );

    // Only a missing file gets the advice: a directory is there but unreadable.
    let e = Config::load(tmp.path()).unwrap_err().to_string();
    assert!(e.starts_with("reading config"), "{e}");
}

#[test]
fn failed_entries_are_judged_but_win_only_if_another_did_not_fail() {
    let agent = |name: &str, script: &str, secs: u64| {
        format!(
            "[[competitors]]\nname = \"{name}\"\ntimeout_secs = {secs}\ncommand = [\"sh\", \"-c\", \
             \"case $(cat) in *capital*) echo Paris; exit 0;; esac; {script}\"]\n"
        )
    };
    let judge = agent("judge", "echo 'WINNER: entry-1'", 1)
        .replace("[[competitors]]", "[judge]")
        .replace("timeout_secs = 1\n", "");
    let tmp = tempfile::tempdir().unwrap();

    let failed = agent("a", "exit 1", 60) + &agent("b", "exit 1", 60) + &judge;
    let outcome = play(
        &Config::parse(&failed).unwrap(),
        LLMS,
        "x",
        &[],
        &tmp.path().join("failed"),
    );
    assert_eq!(outcome.winner, None);
    let verdict = fs::read_to_string(&outcome.verdict_path).unwrap();
    assert!(verdict.contains("WINNER: entry-1"), "still judged");

    // Running out of time is not failing: partial work can win.
    let late = agent("a", "sleep 30", 1) + &agent("b", "exit 1", 60) + &judge;
    let outcome = play(
        &Config::parse(&late).unwrap(),
        LLMS,
        "x",
        &[],
        &tmp.path().join("late"),
    );
    assert_eq!(outcome.entries[0].finish, Finish::TimedOut);
    assert_eq!(outcome.winner.as_deref(), Some("a"));
}
