//! End-to-end matches with shell scripts standing in for LLMs.

use llm_cagematch::{Config, Finish, run_match};
use std::fs;
use std::time::{Duration, Instant};

const LLMS: &str = r#"{"providers": {}}"#;

#[test]
fn runs_competitors_isolated_then_judges() {
    // Competitors record their cwd and prompt; the judge lists the arena.
    let config = Config::parse(
        r#"
        [[competitors]]
        name = "alpha"
        command = ["sh", "-c", "pwd > cwd.txt; printf '%s' \"$0\" > prompt.txt", "{prompt}"]
        [[competitors]]
        name = "beta"
        command = ["sh", "-c", "pwd > cwd.txt; exit 3", "{prompt}"]
        [judge]
        name = "judge"
        command = ["sh", "-c", "ls; echo 'WINNER: entry-1'", "{prompt}"]
        "#,
    )
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("run");

    let outcome = run_match(&config, LLMS, "build a thing", &["hallmark".into()], &out).unwrap();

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
    assert!(prompt.starts_with("build a thing") && prompt.contains("hallmark"));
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
        command = ["sh", "-c", "echo draft > partial.txt; (sleep 2; touch late.txt) & sleep 30", "{prompt}"]
        [[competitors]]
        name = "fast"
        command = ["sh", "-c", "(sleep 2; touch late.txt) & exit 0", "{prompt}"]
        [judge]
        name = "judge"
        command = ["sh", "-c", "cat entry-1/partial.txt; echo 'WINNER: entry-1'", "{prompt}"]
        "#,
    )
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("run");

    let start = Instant::now();
    let outcome = run_match(&config, LLMS, "task", &[], &out).unwrap();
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
    let sleeper = r#"command = ["sh", "-c", "sleep 1", "{prompt}"]"#;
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
        command = ["sh", "-c", "echo 'WINNER: entry-3'", "{{prompt}}"]
        "#
    ))
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();

    let start = Instant::now();
    let outcome = run_match(&config, LLMS, "task", &[], &tmp.path().join("run")).unwrap();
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
    fs::write(&opencode, "#!/bin/sh\ncp opencode.json seen.json\n").unwrap();
    fs::set_permissions(&opencode, fs::Permissions::from_mode(0o755)).unwrap();
    let config = Config::parse(&format!(
        r#"
        [[competitors]]
        name = "oc"
        command = ["{oc}", "{{prompt}}"]
        [[competitors]]
        name = "other"
        command = ["sh", "-c", "ls -A > seen.txt", "{{prompt}}"]
        [judge]
        name = "judge"
        command = ["sh", "-c", "echo 'WINNER: entry-1'", "{{prompt}}"]
        "#,
        oc = opencode.display()
    ))
    .unwrap();
    let out = tmp.path().join("run");
    let llms = r#"{"providers": {"x": {}}}"#;

    run_match(&config, llms, "task", &[], &out).unwrap();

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
