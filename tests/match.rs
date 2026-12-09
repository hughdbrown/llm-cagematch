//! End-to-end match with shell scripts standing in for LLMs.

use llm_cagematch::{Config, run_match};
use std::fs;

#[test]
fn runs_competitors_isolated_then_judges() {
    // Competitors record their cwd and what they can see; the judge lists the arena.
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

    let outcome = run_match(&config, "build a thing", &["hallmark".into()], &out).unwrap();

    assert_eq!(outcome.winner.as_deref(), Some("alpha"));
    assert!(outcome.entries[0].succeeded);
    assert!(
        !outcome.entries[1].succeeded,
        "nonzero exit is a failure, not an abort"
    );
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
