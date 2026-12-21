//! Suggestions only. No vendor lookup during argument validation or execution.
use std::env;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncReadExt;

const ROWS: [(&str, &str, &str); 3] = [
    (
        "claude-code",
        "claude-opus-5-5, claude-sonnet-5-5, claude-haiku-5-5",
        "low medium high xhigh max",
    ),
    ("codex", "gpt-6.3-astra, gpt-6.2-sol, gpt-6.1-terra", "low medium high xhigh"),
    ("agy", "gemini-4-neon, gemini-4-hydrogen, gemini-4-carbon", "low medium high xhigh"),
];

fn add(names: &mut Vec<String>, id: &str) {
    if !id.is_empty()
        && !id.starts_with('-')
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_graphic() && b != b',')
        && !names.iter().any(|name| name == id)
    {
        names.push(id.to_owned());
    }
}

fn read(path: &Path) -> Option<String> {
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > 4 * 1024 * 1024 {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn directory(var: &str, default: PathBuf) -> PathBuf {
    env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or(default)
}

fn claude(home: &Path) -> Option<PathBuf> {
    let dir = directory("CLAUDE_CONFIG_DIR", home.join(".claude")).join("cache/model-catalog");
    // Catalogs are account-specific. Prefer the last one updated by Claude Code.
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with("-cc.json"))
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path())
}

fn cached_models(
    path: &Path,
    pointer: &str,
    field: &str,
    visible: &[&str],
    key: &str,
) -> Option<Vec<String>> {
    let json: Value = serde_json::from_str(&read(path)?).ok()?;
    let mut names = Vec::new();
    for model in json.pointer(pointer)?.as_array()? {
        if model["disabled"] == true {
            continue;
        }
        if model[field].as_str().is_some_and(|v| visible.contains(&v)) {
            if let Some(id) = model[key].as_str() {
                add(&mut names, id);
            }
        }
    }
    Some(names)
}

fn agy_names(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in text.lines() {
        let Some((id, _)) = line.split_once('\t') else { continue };
        if id.trim().eq_ignore_ascii_case("id") {
            continue;
        }
        let base = match id.rsplit_once('-') {
            Some((base, "none" | "low" | "medium" | "high" | "xhigh" | "max")) => base,
            _ => id,
        };
        add(&mut names, base);
    }
    names
}

fn agy(home: &Path) -> Option<Vec<String>> {
    let dir = directory("XDG_CACHE_HOME", home.join(".cache")).join("tau");
    let cache = dir.join("agy-models");
    let age = cache.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    if age.is_some_and(|a| a < Duration::from_secs(900)) {
        let names = agy_names(&read(&cache).unwrap_or_default());
        if !names.is_empty() {
            return Some(names);
        }
    }

    // Stay inside Aeon's four-second probe deadline, including stdout collection.
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
    // Lead the probe group with a watcher. Only Tau holds the pipe writer, so
    // even SIGKILL from Aeon delivers EOF. PID 0 targets the watcher's
    // own group, including any children left behind by an agy wrapper.
    let mut watcher = std::process::Command::new("/bin/sh")
        .env_clear()
        .args(["-c", "read -r line; kill -KILL 0"])
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let text = runtime.block_on(async {
        let mut command = tokio::process::Command::new("agy");
        for var in crate::subscription::NON_SUBSCRIPTION_VARS {
            command.env_remove(var);
        }
        let mut child = command
            .arg("models")
            .process_group(watcher.id() as libc::pid_t)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let mut stdout = child.stdout.take()?;
        let mut text = String::new();
        let probe = async {
            stdout.read_to_string(&mut text).await?;
            child.wait().await
        };
        let status = tokio::time::timeout(Duration::from_millis(3500), probe).await.ok()?.ok()?;
        status.success().then_some(text)
    });
    // wait closes stdin first, triggering group cleanup on every return path.
    watcher.wait().ok()?;
    let text = text?;
    let names = agy_names(&text);
    if !names.is_empty() && fs::create_dir_all(dir).is_ok() {
        let temp = cache.with_extension(std::process::id().to_string());
        if fs::write(&temp, text).is_ok() {
            let _ = fs::rename(temp, cache);
        }
    }
    Some(names)
}

pub fn catalog(discover: bool) -> String {
    let home = discover.then(|| env::var_os("HOME")).flatten().map(PathBuf::from);
    let extra = home
        .as_ref()
        .and_then(|h| read(&directory("XDG_CONFIG_HOME", h.join(".config")).join("tau/models")))
        .unwrap_or_default();
    let mut rows = Vec::new();
    for (engine, fallback, efforts) in ROWS {
        let mut names = home
            .as_ref()
            .and_then(|h| match engine {
                "claude-code" => cached_models(
                    &claude(h)?,
                    "/catalog/config/models",
                    "section",
                    &["main", "overflow"],
                    "id",
                ),
                "codex" => cached_models(
                    &directory("CODEX_HOME", h.join(".codex")).join("models_cache.json"),
                    "/models",
                    "visibility",
                    &["list"],
                    "slug",
                ),
                _ => agy(h),
            })
            .unwrap_or_default();
        if names.is_empty() {
            names.extend(fallback.split(", ").map(str::to_owned));
        }
        for line in extra.lines() {
            let mut fields = line.split_whitespace();
            if let (Some(e), Some(id), None) = (fields.next(), fields.next(), fields.next()) {
                if e == engine {
                    add(&mut names, id);
                }
            }
        }
        // Preserve the original padding and at least two spaces between columns.
        let width = if engine == "claude-code" { 54 } else { 53 };
        rows.push(format!("{engine:<14}{:<width$}  {efforts}", names.join(", ")));
    }
    rows.join("\n")
}
