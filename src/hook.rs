//! Claude Code integration: `ptrack hook claude-code` is called by Claude
//! Code's hooks, and `ptrack hook install` registers it in settings.json.
//!
//! - PreToolUse (Bash and PowerShell): long-running commands (and every
//!   background command) are rewritten to run through `ptrack run`, labelled
//!   with the tool call's description and tagged with the session and prompt
//!   ids. EVERY shell tool the agent can start a process with must be covered:
//!   a tool the hook ignores is a blind spot, and the agent can end up in it
//!   without noticing (2026-11-24: a one-hour gate started with the PowerShell
//!   tool was invisible to the owner and died silently with the session).
//!   `ptrack hook status` reports which tools are covered. No other change:
//!   the agent sees the same output and exit code. The hook picks the job id
//!   itself, so its reply can tell the user (`systemMessage`) how to follow
//!   the job before it even starts.
//! - UserPromptSubmit: keeps a short preview of each prompt, so jobs can show
//!   which request started them.
//!
//! The hook never approves anything: permission decisions stay with Claude
//! Code and the user. Any error means "do nothing", never "block".

use std::fs;
use std::io::Read;
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::job;
use crate::util::{powershell_encoded, truncate};

/// Programs that are long-running whatever their arguments.
const LONG_PROGRAMS: &[&str] = &[
    "ant",
    "bazel",
    "cmake",
    "cypress",
    "flutter",
    "gradle",
    "gradlew",
    "jest",
    "make",
    "mocha",
    "msbuild",
    "mvn",
    "mvnw",
    "ninja",
    "nox",
    "playwright",
    "pytest",
    "rspec",
    "sbt",
    "tox",
    "tsc",
    "vitest",
    "webpack",
    "xcodebuild",
];

/// Program + first argument pairs that are long-running.
const LONG_SUBCOMMANDS: &[(&str, &[&str])] = &[
    (
        "npm",
        &[
            "install", "i", "ci", "test", "t", "run", "start", "build", "exec",
        ],
    ),
    ("yarn", &["install", "test", "run", "build", "start", "dev"]),
    (
        "pnpm",
        &[
            "install", "i", "test", "run", "build", "start", "dev", "exec",
        ],
    ),
    ("bun", &["install", "test", "run", "build"]),
    ("deno", &["test", "task", "run", "compile"]),
    (
        "cargo",
        &[
            "build", "b", "test", "t", "run", "r", "check", "c", "clippy", "bench", "install",
            "nextest", "doc",
        ],
    ),
    ("go", &["build", "test", "run", "generate", "install"]),
    ("dotnet", &["build", "test", "run", "restore", "publish"]),
    ("docker", &["build", "compose", "run", "pull", "push"]),
    ("docker-compose", &["up", "build", "run", "pull"]),
    ("pip", &["install"]),
    ("pip3", &["install"]),
    ("uv", &["sync", "pip", "run"]),
    ("poetry", &["install", "run"]),
    ("python", &["-m"]),
    ("python3", &["-m"]),
    ("py", &["-m"]),
    ("terraform", &["init", "plan", "apply"]),
    ("swift", &["build", "test"]),
    ("mix", &["test", "compile", "deps.get"]),
    ("composer", &["install", "update"]),
    ("bundle", &["install", "exec"]),
];

/// Runners that execute another tool given as the next word.
const RUNNERS: &[&str] = &["npx", "pnpx", "bunx", "time", "nice", "nohup"];

/// The Claude Code tools that run a shell command and so can start a long process. Every one must be covered by the
/// hook's matcher; add a tool here and `install`, `status` and the wrapping all follow.
pub const SHELL_TOOLS: &[&str] = &["Bash", "PowerShell"];

/// The matcher `install` registers: every shell tool, as a Claude Code regex alternation.
fn matcher() -> String {
    SHELL_TOOLS.join("|")
}

/// Does a hook `matcher` (as written in settings.json) select `tool`? Claude Code matchers are regexes over the tool
/// name; the forms people actually write are an exact name, an alternation (`Bash|PowerShell`), a `Prefix.*`
/// wildcard, or empty / `*` for everything. Anything fancier counts as NOT covering, so `status` errs on the loud side.
pub fn matcher_covers(matcher: Option<&str>, tool: &str) -> bool {
    match matcher.map(str::trim) {
        None | Some("") | Some("*") => true,
        Some(m) => m.split('|').map(str::trim).any(|alt| {
            alt == tool
                || alt == "*"
                || alt == ".*"
                || alt
                    .strip_suffix(".*")
                    .is_some_and(|prefix| tool.starts_with(prefix))
        }),
    }
}

/// Entry point for `ptrack hook claude-code`. Always exits 0.
pub fn run_claude_code(wrap_all: bool) -> i32 {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return 0;
    }
    let Ok(event) = serde_json::from_str::<Value>(&input) else {
        return 0;
    };
    match event["hook_event_name"].as_str() {
        Some("PreToolUse") => {
            if let Some(out) = pre_tool_use(&event, wrap_all) {
                println!("{out}");
            }
        }
        Some("UserPromptSubmit") => record_prompt(&event),
        _ => {}
    }
    0
}

fn pre_tool_use(event: &Value, wrap_all: bool) -> Option<Value> {
    let tool = event["tool_name"].as_str()?;
    if !SHELL_TOOLS.contains(&tool) {
        return None;
    }
    let input = &event["tool_input"];
    let command = input["command"].as_str()?;
    let background = input["run_in_background"].as_bool().unwrap_or(false);
    if !should_wrap(command, background, wrap_all) {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let id = job::fresh_id();
    let wrap_for = if tool == "PowerShell" {
        wrap_powershell
    } else {
        wrap
    };
    let wrapped = wrap_for(
        &exe.display().to_string(),
        &id,
        command,
        input["description"].as_str(),
        event["session_id"].as_str(),
        event["prompt_id"].as_str(),
    );
    // updatedInput replaces the whole tool input, so keep the other fields.
    let mut updated = input.clone();
    updated["command"] = Value::String(wrapped);
    Some(json!({
        // Shown to the user only; the agent sees the job id in the output.
        "systemMessage": follow_hint(&id),
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "updatedInput": updated,
        }
    }))
}

pub fn should_wrap(command: &str, background: bool, wrap_all: bool) -> bool {
    if command.contains("ptrack") || command.trim().is_empty() {
        return false;
    }
    if background || wrap_all {
        return true;
    }
    command.split(['\n', ';', '|', '&']).any(is_long_running)
}

fn is_long_running(segment: &str) -> bool {
    let mut words = segment
        .split_whitespace()
        .skip_while(|w| w.contains('=') && !w.starts_with('-')) // FOO=bar env prefixes
        .map(|w| w.trim_matches(|c| c == '"' || c == '\''));
    let mut program = match words.next() {
        Some(w) => program_name(w),
        None => return false,
    };
    while RUNNERS.contains(&program.as_str()) {
        match words.next() {
            Some(w) => program = program_name(w),
            None => return false,
        }
    }
    if LONG_PROGRAMS.contains(&program.as_str()) {
        return true;
    }
    let first_arg = words.next().unwrap_or("");
    // `yarn` alone installs dependencies.
    if program == "yarn" && first_arg.is_empty() {
        return true;
    }
    LONG_SUBCOMMANDS
        .iter()
        .any(|(p, subs)| *p == program && subs.contains(&first_arg))
}

/// `./gradlew.bat` -> `gradlew`, `C:\x\npm.cmd` -> `npm`.
fn program_name(word: &str) -> String {
    let base = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let lower = base.to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".sh", ".ps1"] {
        if let Some(stem) = lower.strip_suffix(ext) {
            return stem.to_string();
        }
    }
    lower
}

/// How to follow a job, for the user. Claude Code shows it after its own
/// "PreToolUse:Bash says:" prefix, so it is a plain sentence, not a list.
/// With a dashboard open, it leads with a link people can just click.
pub fn follow_hint(id: &str) -> String {
    match crate::web::ensure_dashboard_url() {
        Some(url) => format!(
            "This command runs as ptrack job {id}. View running ptrack jobs: {url} \
             (or run \"ptrack tail {id} -f\" in a terminal)."
        ),
        None => format!(
            "This command runs as ptrack job {id}. To watch it live, run \"ptrack tail {id} -f\" \
             in a terminal, or open it in your browser with \"ptrack ui --job {id}\"."
        ),
    }
}

/// Builds `'<ptrack>' run --job-id <id> -l '<label>' --session .. --prompt-id .. -- "$BASH" -c '<command>'`.
/// The command keeps running in the same kind of shell the agent uses.
pub fn wrap(
    exe: &str,
    id: &str,
    command: &str,
    label: Option<&str>,
    session: Option<&str>,
    prompt_id: Option<&str>,
) -> String {
    let mut parts = vec![
        sh_quote(&exe.replace('\\', "/")),
        "run".to_string(),
        "--job-id".to_string(),
        sh_quote(id),
    ];
    let label = label.filter(|l| !l.trim().is_empty());
    for (flag, value) in [
        ("-l", label),
        ("--session", session),
        ("--prompt-id", prompt_id),
    ] {
        if let Some(v) = value {
            parts.push(flag.to_string());
            parts.push(sh_quote(&truncate(v, 80)));
        }
    }
    parts.push("--".to_string());
    parts.push("\"${BASH:-${SHELL:-sh}}\"".to_string());
    parts.push("-c".to_string());
    // Git Bash rewrites arguments that start with '/' into Windows paths when
    // calling a native program; a leading space keeps the script untouched.
    let script = if cfg!(windows) {
        format!(" {command}")
    } else {
        command.to_string()
    };
    parts.push(sh_quote(&script));
    parts.join(" ")
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// What the child shell runs: decode the command from `PTRACK_PS_B64`, drop that variable so it does not leak into the
/// user's command, and run the text. This string is fixed: no user text is ever part of it.
const PS_RUN_ENCODED: &str = "$ptrackScript = [Text.Encoding]::Unicode.GetString([Convert]::FromBase64String($env:PTRACK_PS_B64)); \
                              Remove-Item Env:PTRACK_PS_B64; Invoke-Expression $ptrackScript";

/// Builds `$env:PTRACK_PS_B64 = '<base64>'; $ptrackShell = (Get-Process -Id $PID).Path; & '<ptrack>' run --job-id '<id>'
/// -l '<label>' ... -- $ptrackShell -NoLogo -NonInteractive -Command '<PS_RUN_ENCODED>' ; exit $LASTEXITCODE` for the
/// PowerShell tool. The command runs in the same kind of shell the agent uses (`$ptrackShell` is the very executable
/// running this call: `pwsh` or Windows PowerShell).
///
/// The command travels as base64 in an ENVIRONMENT VARIABLE and the child runs a fixed `-Command`, so no part of it is
/// ever pasted into script source: nothing to quote, nothing to inject. `-EncodedCommand` is deliberately NOT used:
/// measured on 2026-11-24, Windows PowerShell 5.1 then prints a `#< CLIXML` block (information and progress records)
/// on stderr whatever `-OutputFormat` says, and pwsh needs `-OutputFormat Text` to avoid it; this form is clean on both,
/// keeps the exit code, and leaves the user's own errors and output untouched.
pub fn wrap_powershell(
    exe: &str,
    id: &str,
    command: &str,
    label: Option<&str>,
    session: Option<&str>,
    prompt_id: Option<&str>,
) -> String {
    let mut parts = vec![
        format!(
            "$env:PTRACK_PS_B64 = {};",
            ps_quote(&powershell_encoded(command))
        ),
        "$ptrackShell = (Get-Process -Id $PID).Path;".to_string(),
        "&".to_string(),
        ps_quote(&exe.replace('\\', "/")),
        "run".to_string(),
        "--job-id".to_string(),
        ps_quote(id),
    ];
    let label = label.filter(|l| !l.trim().is_empty());
    for (flag, value) in [
        ("-l", label),
        ("--session", session),
        ("--prompt-id", prompt_id),
    ] {
        if let Some(v) = value {
            parts.push(flag.to_string());
            parts.push(ps_quote(&truncate(v, 80)));
        }
    }
    parts.push("--".to_string());
    parts.push("$ptrackShell".to_string());
    parts.push("-NoLogo".to_string());
    parts.push("-NonInteractive".to_string());
    parts.push("-Command".to_string());
    parts.push(ps_quote(PS_RUN_ENCODED));
    // ptrack run exits with the child's code; say so explicitly so the tool sees a failure as a failure.
    parts.push("; exit $LASTEXITCODE".to_string());
    parts.join(" ")
}

/// A PowerShell single-quoted string: the only escape inside one is a doubled quote.
fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn record_prompt(event: &Value) {
    let (Some(id), Some(prompt)) = (event["prompt_id"].as_str(), event["prompt"].as_str()) else {
        return;
    };
    if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return;
    }
    let one_line = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    let dir = job::prompts_dir();
    if fs::create_dir_all(&dir).is_ok() {
        let _ = fs::write(dir.join(format!("{id}.txt")), truncate(&one_line, 200));
    }
}

// ---------------------------------------------------------------- install

pub struct InstallOpts {
    pub project: bool,
    pub wrap_all: bool,
    pub record_prompts: bool,
}

fn settings_path(project: bool) -> Result<PathBuf, String> {
    if project {
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        return Ok(cwd.join(".claude").join("settings.local.json"));
    }
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return Ok(PathBuf::from(dir).join("settings.json"));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .ok_or("cannot find your home folder")?;
    Ok(PathBuf::from(home).join(".claude").join("settings.json"))
}

fn is_ours(entry: &Value) -> bool {
    entry["hooks"].as_array().is_some_and(|hooks| {
        hooks.iter().any(|h| {
            h["command"]
                .as_str()
                .is_some_and(|c| c.contains("ptrack") && c.contains("hook claude-code"))
        })
    })
}

fn load_settings(path: &PathBuf) -> Result<Value, String> {
    match fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(json!({})),
        Ok(text) => serde_json::from_str(&text).map_err(|e| {
            format!(
                "{} is not valid JSON ({e}); fix it first, nothing was changed",
                path.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn save_settings(path: &PathBuf, settings: &Value) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    if path.exists() {
        let backup = path.with_extension("json.ptrack-backup");
        fs::copy(path, &backup).map_err(|e| format!("cannot back up settings: {e}"))?;
    }
    let text = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    fs::write(path, text + "\n").map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Removes our entries from every hook event; returns how many were removed.
fn remove_ours(settings: &mut Value) -> usize {
    let mut removed = 0;
    if let Some(hooks) = settings["hooks"].as_object_mut() {
        for entries in hooks.values_mut() {
            if let Some(list) = entries.as_array_mut() {
                let before = list.len();
                list.retain(|e| !is_ours(e));
                removed += before - list.len();
            }
        }
        hooks.retain(|_, v| v.as_array().is_none_or(|a| !a.is_empty()));
    }
    if settings["hooks"].as_object().is_some_and(|h| h.is_empty()) {
        settings.as_object_mut().map(|o| o.remove("hooks"));
    }
    removed
}

pub fn install(opts: InstallOpts) -> Result<i32, String> {
    let path = settings_path(opts.project)?;
    let mut settings = load_settings(&path)?;
    if !settings.is_object() {
        return Err(format!("{} does not contain a JSON object", path.display()));
    }
    remove_ours(&mut settings);

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = format!(
        "\"{}\" hook claude-code",
        exe.display().to_string().replace('\\', "/")
    );
    if opts.wrap_all {
        command.push_str(" --all");
    }
    let handler = json!([{ "type": "command", "command": command }]);
    if !settings["hooks"].is_object() {
        settings["hooks"] = json!({});
    }
    let hooks = &mut settings["hooks"];
    let mut add = |event: &str, entry: Value| {
        if !hooks[event].is_array() {
            hooks[event] = json!([]);
        }
        hooks[event].as_array_mut().unwrap().push(entry);
    };
    add(
        "PreToolUse",
        json!({ "matcher": matcher(), "hooks": handler.clone() }),
    );
    if opts.record_prompts {
        add("UserPromptSubmit", json!({ "hooks": handler }));
    }
    save_settings(&path, &settings)?;

    println!(
        "Installed the ptrack hook for Claude Code in {}",
        path.display()
    );
    println!(
        "  {} through ptrack; prompts {}.",
        if opts.wrap_all {
            "every Bash and PowerShell command now runs"
        } else {
            "long-running and background Bash and PowerShell commands now run"
        },
        if opts.record_prompts {
            "are linked to their jobs (first 200 characters kept locally)"
        } else {
            "are not recorded"
        }
    );
    println!("  Restart Claude Code (or open /hooks) for it to take effect.");
    println!(
        "  Undo with: ptrack hook uninstall{}",
        if opts.project { " --project" } else { "" }
    );
    Ok(0)
}

pub fn uninstall(project: bool) -> Result<i32, String> {
    let path = settings_path(project)?;
    if !path.exists() {
        println!("Nothing to remove: {} does not exist", path.display());
        return Ok(0);
    }
    let mut settings = load_settings(&path)?;
    let removed = remove_ours(&mut settings);
    if removed == 0 {
        println!("No ptrack hook found in {}", path.display());
        return Ok(0);
    }
    save_settings(&path, &settings)?;
    println!("Removed the ptrack hook from {}", path.display());
    Ok(0)
}

/// A settings.json that carries a ptrack PreToolUse hook, and the matchers it registers it under.
struct HookFile {
    path: PathBuf,
    matchers: Vec<Option<String>>,
}

/// Claude Code merges hooks from the user's settings and the project's two settings files, so coverage is the union.
fn hook_files() -> Vec<HookFile> {
    let mut candidates = Vec::new();
    if let Ok(user) = settings_path(false) {
        candidates.push(user);
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(".claude").join("settings.json"));
        candidates.push(cwd.join(".claude").join("settings.local.json"));
    }
    candidates
        .into_iter()
        .filter_map(|path| {
            let settings = load_settings(&path).ok()?;
            let matchers: Vec<Option<String>> = settings["hooks"]["PreToolUse"]
                .as_array()?
                .iter()
                .filter(|entry| is_ours(entry))
                .map(|entry| entry["matcher"].as_str().map(String::from))
                .collect();
            (!matchers.is_empty()).then_some(HookFile { path, matchers })
        })
        .collect()
}

/// `ptrack hook status [--json]`: which shell tools the installed hook covers. Exit 0 when every one is covered, 1
/// when one is not or no hook is installed, so a script, a CI step or a session start can fail loudly instead of an
/// agent finding out by accident that it was running blind.
pub fn status(json_out: bool) -> Result<i32, String> {
    let files = hook_files();
    let is_covered = |tool: &str| {
        files.iter().any(|f| {
            f.matchers
                .iter()
                .any(|m| matcher_covers(m.as_deref(), tool))
        })
    };
    let covered: Vec<&str> = SHELL_TOOLS
        .iter()
        .copied()
        .filter(|t| is_covered(t))
        .collect();
    let uncovered: Vec<&str> = SHELL_TOOLS
        .iter()
        .copied()
        .filter(|t| !is_covered(t))
        .collect();
    let code = if uncovered.is_empty() { 0 } else { 1 };
    if json_out {
        let listed: Vec<Value> = files
            .iter()
            .map(|f| json!({ "path": f.path.display().to_string(), "matchers": f.matchers }))
            .collect();
        println!(
            "{}",
            json!({ "installed": !files.is_empty(), "covered": covered, "uncovered": uncovered, "files": listed })
        );
        return Ok(code);
    }
    if files.is_empty() {
        println!(
            "No ptrack hook is installed for Claude Code, so no command an agent starts is tracked."
        );
        println!("Fix: ptrack hook install   (then restart Claude Code)");
        return Ok(code);
    }
    println!("ptrack hook for Claude Code:");
    for f in &files {
        for m in &f.matchers {
            let shown = m
                .as_deref()
                .map_or("(every tool)".to_string(), |m| format!("\"{m}\""));
            println!("  {}  PreToolUse matcher {shown}", f.path.display());
        }
    }
    for tool in SHELL_TOOLS {
        if covered.contains(tool) {
            println!("  {tool:<11} covered");
        } else {
            println!(
                "  {tool:<11} NOT covered: a long command started with this tool is invisible to ptrack"
            );
        }
    }
    if !uncovered.is_empty() {
        println!(
            "Fix: ptrack hook install   (it replaces the old entry; then restart Claude Code)"
        );
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_long_commands_only() {
        for cmd in [
            "npm test",
            "cd app && ./gradlew build",
            "CI=1 npx jest --watch=false",
            "cargo build --release 2>&1 | tail -5",
            "python -m pytest tests/",
            "yarn",
            "C:/tools/mvn.cmd package",
        ] {
            assert!(should_wrap(cmd, false, false), "{cmd}");
        }
        for cmd in [
            "ls -la",
            "git status",
            "npm --version",
            "cat Cargo.toml",
            "echo make",
            "ptrack list",
        ] {
            assert!(!should_wrap(cmd, false, false), "{cmd}");
        }
        assert!(
            should_wrap("ls", true, false),
            "background commands are always wrapped"
        );
        assert!(should_wrap("ls", false, true), "--all wraps everything");
        assert!(
            !should_wrap("ptrack run -- make", true, true),
            "never wrap twice"
        );
    }

    #[test]
    fn wrap_quotes_everything() {
        let w = wrap(
            "C:\\p\\ptrack.exe",
            "ab12cd",
            "echo 'hi' && make",
            Some("Build it's thing"),
            Some("s1"),
            None,
        );
        assert!(w.starts_with("'C:/p/ptrack.exe' run --job-id 'ab12cd' -l 'Build it'\\''s thing' --session 's1' -- \"${BASH:-${SHELL:-sh}}\" -c '"));
        assert!(w.ends_with("echo '\\''hi'\\'' && make'"));
    }

    #[test]
    fn powershell_wrapping_never_pastes_the_command_into_script_source() {
        let command = "Write-Host 'it''s \"quoted\"'; $x = 1 | Out-Null";
        let w = wrap_powershell(
            "C:\\p\\ptrack.exe",
            "ab12cd",
            command,
            Some("Build it's thing"),
            Some("s1"),
            None,
        );
        assert!(w.starts_with(&format!(
            "$env:PTRACK_PS_B64 = '{}'; $ptrackShell = (Get-Process -Id $PID).Path; & 'C:/p/ptrack.exe' run \
             --job-id 'ab12cd' -l 'Build it''s thing' --session 's1' -- $ptrackShell -NoLogo -NonInteractive -Command '",
            powershell_encoded(command)
        )));
        assert!(w.ends_with("' ; exit $LASTEXITCODE"));
        assert!(
            !w.contains("Write-Host") && !w.contains("Out-Null"),
            "the command must travel as base64, never as script text: {w}"
        );
        assert!(
            !w.contains("-EncodedCommand"),
            "-EncodedCommand makes Windows PowerShell 5.1 print a CLIXML block on stderr: {w}"
        );
        // The part the child shell runs is fixed: the user's command never changes it.
        let other = wrap_powershell("C:\\p\\ptrack.exe", "ab12cd", "Get-Date", None, None, None);
        assert!(other.contains(&format!("-Command {}", ps_quote(PS_RUN_ENCODED))));
        assert!(w.contains(&format!("-Command {}", ps_quote(PS_RUN_ENCODED))));
    }

    #[test]
    fn both_shell_tools_are_wrapped_and_nothing_else() {
        let event = |tool: &str, command: &str, background: bool| {
            json!({
                "hook_event_name": "PreToolUse", "tool_name": tool, "session_id": "s1",
                "tool_input": { "command": command, "run_in_background": background, "description": "d" }
            })
        };
        for tool in SHELL_TOOLS {
            let out = pre_tool_use(&event(tool, "Start-Sleep 600", true), false)
                .unwrap_or_else(|| panic!("a background {tool} command must be wrapped"));
            let wrapped = out["hookSpecificOutput"]["updatedInput"]["command"]
                .as_str()
                .unwrap();
            assert!(wrapped.contains("run --job-id"), "{tool}: {wrapped}");
            assert_eq!(
                wrapped.contains("PTRACK_PS_B64"),
                *tool == "PowerShell",
                "{tool}: only PowerShell gets an encoded command"
            );
            assert!(
                pre_tool_use(&event(tool, "git status", false), false).is_none(),
                "a short foreground {tool} command is left alone"
            );
        }
        assert!(pre_tool_use(&event("Edit", "x", true), false).is_none());
        assert!(pre_tool_use(&event("Read", "x", true), false).is_none());
    }

    #[test]
    fn matcher_coverage_knows_the_forms_people_write() {
        for (matcher, tool, covered) in [
            (Some("Bash"), "Bash", true),
            (Some("Bash"), "PowerShell", false), // the 2026-11-24 blind spot
            (Some("Bash|PowerShell"), "PowerShell", true),
            (Some("Bash | PowerShell"), "PowerShell", true),
            (Some("Power.*"), "PowerShell", true),
            (Some("Edit|Write"), "Bash", false),
            (Some("*"), "PowerShell", true),
            (Some(""), "PowerShell", true),
            (None, "PowerShell", true),
            (Some("bash"), "Bash", false), // names are case-sensitive in Claude Code
        ] {
            assert_eq!(
                matcher_covers(matcher, tool),
                covered,
                "{matcher:?} / {tool}"
            );
        }
    }

    #[test]
    fn install_registers_every_shell_tool() {
        assert_eq!(matcher(), "Bash|PowerShell");
        for tool in SHELL_TOOLS {
            assert!(matcher_covers(Some(&matcher()), tool));
        }
    }

    #[test]
    fn install_and_uninstall_keep_other_settings() {
        let mut s = json!({
            "model": "x",
            "hooks": { "PreToolUse": [ { "matcher": "Edit", "hooks": [ { "type": "command", "command": "fmt.sh" } ] } ] }
        });
        s["hooks"]["PreToolUse"].as_array_mut().unwrap().push(json!({
            "matcher": "Bash", "hooks": [ { "type": "command", "command": "\"/x/ptrack\" hook claude-code" } ]
        }));
        assert_eq!(remove_ours(&mut s), 1);
        assert_eq!(s["model"], "x");
        assert_eq!(s["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        let mut only_ours = json!({ "hooks": { "UserPromptSubmit": [ { "hooks": [ { "type": "command", "command": "ptrack hook claude-code" } ] } ] } });
        assert_eq!(remove_ours(&mut only_ours), 1);
        assert_eq!(only_ours, json!({}));
    }
}
