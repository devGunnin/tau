mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const FALLBACK: &str = "\
claude-code   claude-opus-5-5, claude-sonnet-5-5, claude-haiku-5-5    low medium high xhigh max
codex         gpt-6.3-astra, gpt-6.2-sol, gpt-6.1-terra              low medium high xhigh
agy           gemini-4-neon, gemini-4-hydrogen, gemini-4-carbon      low medium high xhigh
";

fn models(home: &Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_tau"))
        .env_clear()
        .env("GEMINI_API_KEY", "must-be-removed")
        .env("HOME", home)
        .env("PATH", home)
        .arg("models")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    String::from_utf8(output.stdout).unwrap()
}

fn agy(home: &Path, body: &str) {
    let path = home.join("agy");
    fs::write(
        &path,
        format!("#!/bin/sh\n[ -z \"$GEMINI_API_KEY\" ] && [ \"$*\" = models ] || exit 1\n{body}\n"),
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn discovers_visible_ids_normalizes_effort_and_caches_agy() {
    let home = common::scratch("models-discover");
    let dir = home.join(".claude/cache/model-catalog");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("account-cc.json"), r#"{"catalog":{"config":{"models":[{"section":"main","id":"new"},{"section":"main","id":"off","disabled":true},{"section":"deprecated","id":"old"},{"section":"overflow","id":"more"}]}}}"#).unwrap();
    fs::create_dir(home.join(".codex")).unwrap();
    fs::write(home.join(".codex/models_cache.json"), r#"{"models":[{"visibility":"hide","slug":"secret"},{"visibility":"list","slug":"future"}]}"#).unwrap();
    agy(
        &home,
        "printf 'ID\\tName\\nId\\tDisplay Name\\nfuture-high\\tHigh\\nfuture-low\\tLow\\nplain\\tPlain\\n'",
    );
    let first = models(&home);
    let columns: Vec<Vec<_>> = first
        .lines()
        .map(|l| l.split("  ").map(str::trim).filter(|c| !c.is_empty()).collect())
        .collect();
    assert_eq!(
        columns,
        [
            ["claude-code", "new, more", "low medium high xhigh max"],
            ["codex", "future", "low medium high xhigh"],
            ["agy", "future, plain", "low medium high xhigh"],
        ]
    );
    fs::remove_file(home.join("agy")).unwrap();
    assert_eq!(models(&home), first);
}

#[test]
fn missing_invalid_empty_or_failed_sources_preserve_original_bytes() {
    let home = common::scratch("models-fallback");
    assert_eq!(models(&home), FALLBACK);
    fs::create_dir(home.join(".codex")).unwrap();
    fs::write(home.join(".codex/models_cache.json"), "{").unwrap();
    agy(&home, "printf 'bad\\tBad\\n'; exit 1");
    assert_eq!(models(&home), FALLBACK);
    fs::write(home.join(".codex/models_cache.json"), r#"{"models":[]}"#).unwrap();
    agy(&home, "echo unexpected");
    assert_eq!(models(&home), FALLBACK);
}

#[test]
fn additions_are_per_engine_and_cannot_change_columns() {
    let home = common::scratch("models-extra");
    fs::create_dir_all(home.join(".config/tau")).unwrap();
    fs::write(
        home.join(".config/tau/models"),
        "codex vendor/new\ncodex vendor/new\nagy bad,id\nagy extra  column\nunknown xx\n",
    )
    .unwrap();
    assert_eq!(models(&home), FALLBACK.replace("terra              ", "terra, vendor/new  "));
}

#[test]
fn slow_agy_falls_back_and_kills_the_wrappers_child() {
    let home = common::scratch("models-timeout");
    agy(&home, r#"/bin/sleep 30 & echo $! > "$HOME/pid"; wait"#);
    let start = std::time::Instant::now();
    assert_eq!(models(&home), FALLBACK);
    assert!(start.elapsed().as_secs() < 8);
    let pid = fs::read_to_string(home.join("pid")).unwrap().trim().parse().unwrap();
    common::wait_until(|| !common::is_alive(pid));
}
