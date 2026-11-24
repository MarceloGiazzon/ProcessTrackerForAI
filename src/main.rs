//! ptrack: see and control the long-running processes your AI agents start.

mod commands;
mod config;
mod cpu;
#[cfg(unix)]
mod guard;
mod hook;
mod job;
mod mcp;
mod notify;
mod output;
mod platform;
mod supervise;
mod util;
mod web;

use std::collections::VecDeque;
use std::process::ExitCode;

use supervise::RunOpts;

const HELP: &str = "\
ptrack - see and control the long-running processes your AI agents start

USAGE
  ptrack run [options] -- <command> [args...]   run a command as a tracked job
  ptrack list [--all] [--here] [--project NAME] [--tag TAG] [--json]
                                                what is running, and what ran recently
  ptrack status [ID] [--json]                   details of one job (default: newest)
  ptrack tail [ID] [-n LINES] [-f]              show the job's output (-f: follow)
  ptrack wait [ID] [--timeout SECS] [-n LINES]  block until the job ends; exits with its code
  ptrack stop ID [--grace SECS] [--force]       stop the job and everything it started
  ptrack pause ID | ptrack resume ID            freeze / unfreeze the whole job
  ptrack rerun ID [-d] [-q]                     run a finished job's command again (same folder)
  ptrack prune [--days N] [--all]               delete finished jobs (default: older than 7 days)
  ptrack ui [--port N] [--no-open] [--job ID]   live dashboard in your browser (this computer only);
                                                --job opens it on that job; reuses a running one;
                                                search and tick jobs to copy, download or stop them
  ptrack mcp [--allow-control]                  MCP server for AI agents (stdio); read-only unless
                                                --allow-control (adds stop / pause / resume / rerun)
  ptrack hook install [--project] [--all] [--no-prompts]
                                                make Claude Code run long commands through ptrack
                                                (Bash and PowerShell: every shell tool is covered)
  ptrack hook uninstall [--project]             remove that hook again
  ptrack hook status [--json]                   which shell tools the hook covers; exit 1 if one is
                                                not (a long command started with it would be invisible)
  ptrack require [--quiet]                      exit 0 inside a ptrack job, 3 outside: put it at the top
                                                of a long script so an untracked start fails at once
  ptrack notify [on|off|min-seconds N|test]     desktop notification when a job ends
                                                (off by default; only jobs >= 30 s)
  ptrack config [heartbeat-seconds N]           show or change settings: while a job prints nothing,
                                                add a '# [ptrack]' line to its log every N s
                                                (default 30; 0 = off; or PTRACK_HEARTBEAT_SECONDS)
  ptrack config quiet-after SECS                a running job silent this long shows as 'quiet'
                                                while it still uses CPU (default 60)
  ptrack config stalled-after SECS              no output and no CPU this long: 'stalled?', probably
                                                hung; advice only, never acted on (default 300)
  ptrack instructions                           print the text that tells an AI agent to use ptrack
                                                (append it to AGENTS.md, CLAUDE.md, GEMINI.md, ...)
  ptrack notify webhook URL|off                 also POST each finished job to URL
  ptrack notify webhook-format json|text        JSON (Slack, Discord, scripts) or plain text

RUN OPTIONS
  -l, --label TEXT    a human-readable name for the job
  -d, --detach        run in the background and return immediately (prints the job id)
  -q, --quiet         don't echo output; print one summary line (+ last lines on failure)
  -s, --shell         run the command line through the system shell (cmd.exe or sh)
      --project NAME  the project it belongs to (default: the git repository's folder
                      name, else the current folder's name; or PTRACK_PROJECT)
      --tag TAG       a free-form tag to group jobs, e.g. 'CI Watch' (or PTRACK_TAG)
      --agent NAME    who started it (default: detected from AI_AGENT / CLAUDECODE)
      --session ID    agent session (default: detected from CLAUDE_CODE_SESSION_ID)

ID can be a unique prefix of a job id, or 'last'.
Every log starts with '# ptrack' lines (command, folder, pid) and ends with a '# ended:' line
(exit code, duration, how many lines the command printed). A job that printed nothing shows
'(no output)' as its last line.
The command gets PTRACK_JOB_ID, PTRACK_LOG and PTRACK_HEARTBEAT_SECONDS in its environment.
Data folder: set PTRACK_HOME to override the default per-user location.
";

fn main() -> ExitCode {
    let args: VecDeque<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let code = match dispatch(args) {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("ptrack: {msg}");
            2
        }
    };
    // Windows exit codes can be negative (npm exits with -4058). Clamping
    // would turn those into 0, i.e. success, so any negative code becomes 1.
    let code = if code < 0 { 1 } else { code.min(255) };
    ExitCode::from(code as u8)
}

fn dispatch(mut args: VecDeque<String>) -> Result<i32, String> {
    let Some(cmd) = args.pop_front() else {
        print!("{HELP}");
        return Ok(0);
    };
    match cmd.as_str() {
        "run" => Ok(supervise::run(parse_run(args)?)),
        "list" | "ls" => {
            let mut p = Parser::new(args);
            let (mut all, mut here, mut json) = (false, false, false);
            let (mut project, mut tag) = (None, None);
            while let Some(a) = p.next_flag()? {
                match a.as_str() {
                    "--all" | "-a" => all = true,
                    "--here" => here = true,
                    "--json" => json = true,
                    "--project" => project = Some(p.value(&a)?),
                    "--tag" => tag = Some(p.value(&a)?),
                    _ => return Err(unknown(&a)),
                }
            }
            p.no_more()?;
            commands::list(all, here, project.as_deref(), tag.as_deref(), json)
        }
        "instructions" => {
            Parser::new(args).no_more()?;
            print!("{}", commands::AGENT_INSTRUCTIONS);
            Ok(0)
        }
        "status" => {
            let mut p = Parser::new(args);
            let mut json = false;
            while let Some(a) = p.next_flag()? {
                match a.as_str() {
                    "--json" => json = true,
                    _ => return Err(unknown(&a)),
                }
            }
            let id = p.positional();
            p.no_more()?;
            commands::status(id.as_deref(), json)
        }
        "tail" | "logs" => {
            let mut p = Parser::new(args);
            let (mut lines, mut follow) = (40usize, false);
            while let Some(a) = p.next_flag()? {
                match a.as_str() {
                    "-n" | "--lines" => lines = p.number(&a)?,
                    "-f" | "--follow" => follow = true,
                    _ => return Err(unknown(&a)),
                }
            }
            let id = p.positional();
            p.no_more()?;
            commands::tail(id.as_deref(), lines, follow)
        }
        "wait" => {
            let mut p = Parser::new(args);
            let (mut timeout, mut lines) = (None, None);
            while let Some(a) = p.next_flag()? {
                match a.as_str() {
                    "--timeout" | "-t" => timeout = Some(p.number::<u64>(&a)?),
                    "-n" | "--lines" => lines = Some(p.number(&a)?),
                    _ => return Err(unknown(&a)),
                }
            }
            let id = p.positional();
            p.no_more()?;
            commands::wait(id.as_deref(), timeout, lines)
        }
        "require" => {
            let mut p = Parser::new(args);
            let mut quiet = false;
            while let Some(a) = p.next_flag()? {
                match a.as_str() {
                    "--quiet" | "-q" => quiet = true,
                    _ => return Err(unknown(&a)),
                }
            }
            p.no_more()?;
            commands::require(quiet)
        }
        "stop" | "kill" => {
            let mut p = Parser::new(args);
            let mut grace = supervise::DEFAULT_GRACE_MS / 1000;
            while let Some(a) = p.next_flag()? {
                match a.as_str() {
                    "--grace" => grace = p.number(&a)?,
                    "--force" | "-f" => grace = 0,
                    _ => return Err(unknown(&a)),
                }
            }
            let id = p.required_id("stop")?;
            p.no_more()?;
            commands::stop(&id, grace * 1000)
        }
        "rerun" => {
            let mut p = Parser::new(args);
            let (mut detach, mut quiet) = (false, false);
            while let Some(a) = p.next_flag()? {
                match a.as_str() {
                    "-d" | "--detach" => detach = true,
                    "-q" | "--quiet" => quiet = true,
                    _ => return Err(unknown(&a)),
                }
            }
            let id = p.required_id("rerun")?;
            p.no_more()?;
            commands::rerun(&id, detach, quiet)
        }
        "pause" | "resume" => {
            let mut p = Parser::new(args);
            if let Some(a) = p.next_flag()? {
                return Err(unknown(&a));
            }
            let id = p.required_id(&cmd)?;
            p.no_more()?;
            if cmd == "pause" {
                commands::pause(&id)
            } else {
                commands::resume(&id)
            }
        }
        "prune" => {
            let mut p = Parser::new(args);
            let (mut days, mut all) = (7u64, false);
            while let Some(a) = p.next_flag()? {
                match a.as_str() {
                    "--days" => days = p.number(&a)?,
                    "--all" => all = true,
                    _ => return Err(unknown(&a)),
                }
            }
            p.no_more()?;
            commands::prune(if all { 0 } else { days })
        }
        "ui" | "dashboard" => {
            let mut p = Parser::new(args);
            let (mut port, mut open, mut focus) = (None, true, None);
            while let Some(a) = p.next_flag()? {
                match a.as_str() {
                    "--port" | "-p" => port = Some(p.number(&a)?),
                    "--no-open" => open = false,
                    "--job" => focus = Some(p.value(&a)?),
                    _ => return Err(unknown(&a)),
                }
            }
            p.no_more()?;
            // Resolve now, so a prefix or `last` becomes the full id and a
            // wrong id fails here instead of in the browser.
            let focus = match focus {
                Some(q) => Some(job::resolve(Some(&q))?.id),
                None => None,
            };
            Ok(web::serve(port, open, focus.as_deref()))
        }
        "mcp" => {
            let mut p = Parser::new(args);
            let mut allow_control = false;
            while let Some(a) = p.next_flag()? {
                match a.as_str() {
                    "--allow-control" => allow_control = true,
                    _ => return Err(unknown(&a)),
                }
            }
            p.no_more()?;
            Ok(mcp::serve(allow_control))
        }
        "notify" => notify::command(&args.into_iter().collect::<Vec<_>>()),
        "config" => config::command(&args.into_iter().collect::<Vec<_>>()),
        // Internal, started by the supervisor on Unix: see guard.rs.
        #[cfg(unix)]
        "__guard" => {
            let command: Vec<String> = args.into_iter().skip_while(|a| a != "--").skip(1).collect();
            Ok(guard::run(&command))
        }
        "hook" => {
            let what = args.pop_front().unwrap_or_default();
            let mut p = Parser::new(args);
            let (mut project, mut all, mut prompts, mut json) = (false, false, true, false);
            while let Some(a) = p.next_flag()? {
                match a.as_str() {
                    "--project" => project = true,
                    "--all" => all = true,
                    "--no-prompts" => prompts = false,
                    "--json" => json = true,
                    _ => return Err(unknown(&a)),
                }
            }
            p.no_more()?;
            match what.as_str() {
                // Called by Claude Code itself; must never fail loudly.
                "claude-code" => Ok(hook::run_claude_code(all)),
                "install" => hook::install(hook::InstallOpts {
                    project,
                    wrap_all: all,
                    record_prompts: prompts,
                }),
                "uninstall" => hook::uninstall(project),
                "status" => hook::status(json),
                _ => Err("usage: ptrack hook install|uninstall|status [--project] [--json]".into()),
            }
        }
        "help" | "--help" | "-h" => {
            print!("{HELP}");
            Ok(0)
        }
        "version" | "--version" | "-V" => {
            println!("ptrack {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        other => Err(format!("unknown command '{other}' (try: ptrack help)")),
    }
}

fn parse_run(args: VecDeque<String>) -> Result<RunOpts, String> {
    let mut p = Parser::new(args);
    p.command_follows = true;
    let mut opts = RunOpts::default();
    while let Some(a) = p.next_flag()? {
        match a.as_str() {
            "-l" | "--label" => opts.label = Some(p.value(&a)?),
            "-d" | "--detach" => opts.detach = true,
            "-q" | "--quiet" => opts.quiet = true,
            "-s" | "--shell" => opts.shell = true,
            "--agent" => opts.agent = Some(p.value(&a)?),
            "--session" => opts.session = Some(p.value(&a)?),
            "--project" => opts.project = Some(p.value(&a)?),
            "--tag" => opts.tag = Some(p.value(&a)?),
            "--prompt-id" => opts.prompt_id = Some(p.value(&a)?),
            "--cwd" => opts.cwd = Some(p.value(&a)?),
            "--rerun-of" => opts.rerun_of = Some(p.value(&a)?),
            "--background" => opts.background = true,
            "--job-id" => opts.job_id = Some(p.value(&a)?),
            _ => return Err(format!("{} (put the command after --)", unknown(&a))),
        }
    }
    opts.command = p.rest();
    if opts.command.is_empty() || opts.command[0].is_empty() {
        return Err("nothing to run. Usage: ptrack run [options] -- <command> [args...]".into());
    }
    Ok(opts)
}

fn unknown(flag: &str) -> String {
    format!("unknown option '{flag}'")
}

/// Minimal argument reader: flags first, then positionals. `--` ends flags.
struct Parser {
    args: VecDeque<String>,
    positionals: VecDeque<String>,
    ended: bool,
    /// For `run`: the first positional starts the command, ending flags.
    command_follows: bool,
}

impl Parser {
    fn new(args: VecDeque<String>) -> Parser {
        Parser {
            args,
            positionals: VecDeque::new(),
            ended: false,
            command_follows: false,
        }
    }

    /// Next flag. Positionals in between are kept for later, except for
    /// `run`, where the first positional ends flag parsing.
    fn next_flag(&mut self) -> Result<Option<String>, String> {
        if self.ended {
            return Ok(None);
        }
        while let Some(a) = self.args.pop_front() {
            if a == "--" {
                self.ended = true;
                return Ok(None);
            }
            if a.starts_with('-') && a.len() > 1 {
                return Ok(Some(a));
            }
            if self.command_follows {
                self.args.push_front(a);
                self.ended = true;
                return Ok(None);
            }
            self.positionals.push_back(a);
        }
        Ok(None)
    }

    fn value(&mut self, flag: &str) -> Result<String, String> {
        self.args
            .pop_front()
            .ok_or_else(|| format!("{flag} needs a value"))
    }

    fn number<T: std::str::FromStr>(&mut self, flag: &str) -> Result<T, String> {
        let v = self.value(flag)?;
        v.parse()
            .map_err(|_| format!("{flag} needs a number, got '{v}'"))
    }

    fn positional(&mut self) -> Option<String> {
        self.positionals.pop_front().or_else(|| {
            if self.ended {
                self.args.pop_front()
            } else {
                None
            }
        })
    }

    fn required_id(&mut self, cmd: &str) -> Result<String, String> {
        self.positional()
            .ok_or_else(|| format!("{cmd} needs a job id (see: ptrack list)"))
    }

    /// Everything left, for `run`: positionals seen so far, then the rest.
    fn rest(&mut self) -> Vec<String> {
        let mut out: Vec<String> = self.positionals.drain(..).collect();
        out.extend(self.args.drain(..));
        out
    }

    fn no_more(&self) -> Result<(), String> {
        match self.positionals.front().or(self.args.front()) {
            Some(extra) => Err(format!("unexpected argument '{extra}'")),
            None => Ok(()),
        }
    }
}
