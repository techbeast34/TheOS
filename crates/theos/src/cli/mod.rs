//! `theos`: the CLI Claude operates the machine with.
//!
//! Conventions (so an LLM can rely on them):
//! - stdout is always one JSON document (or JSON lines for streams);
//! - failures print `{"ok":false,"error":"…"}` and exit 1;
//! - state-changing commands report themselves to the bus (`act.*`), so the
//!   humans see them on the monitors.

pub mod bus;
pub mod desktop;
pub mod displays;
pub mod health;
pub mod hook;
pub mod limits;
pub mod mem;
pub mod nixos;
pub mod session;
pub mod night;
pub mod system;
pub mod ui;

use clap::{Parser, Subcommand};
use serde_json::{json, Value};

#[derive(Parser)]
#[command(name = "theos", version, about = "Operate TheOS. All output is JSON.")]
pub struct Cli {
    /// Pretty-print JSON (default when stdout is a terminal).
    #[arg(long, global = true)]
    pub pretty: bool,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Snapshot of the whole machine: CPU, memory, GPU, disks, network, displays.
    Sys,
    /// List processes.
    Ps {
        #[arg(long, default_value = "cpu", value_parser = ["cpu", "mem", "pid"])]
        sort: String,
        #[arg(short = 'n', default_value_t = 25)]
        n: usize,
        /// Only processes whose name or command line contains this.
        #[arg(short, long)]
        grep: Option<String>,
        #[arg(short, long)]
        user: Option<String>,
    },
    /// One process in depth.
    Proc {
        pid: i32,
        /// Include the environment.
        #[arg(long)]
        env: bool,
    },
    /// Send a signal to a process.
    Kill {
        pid: i32,
        #[arg(short, long, default_value = "TERM")]
        signal: String,
    },
    /// Read, write and search process memory.
    Mem {
        #[command(subcommand)]
        cmd: mem::MemCmd,
    },
    /// Ask the humans a question and wait for the answer.
    Ask {
        question: Vec<String>,
        /// A choice (repeatable). Humans can always type a free answer too.
        #[arg(short, long = "choice")]
        choices: Vec<String>,
        /// Give up after this many seconds (0 = wait forever).
        #[arg(long, default_value_t = 0.0)]
        timeout: f64,
    },
    /// Offer a task to the humans ("are you there, would you do this?").
    /// Silence means nobody is here: Claude carries on after the timeout.
    Handoff {
        task: Vec<String>,
        /// Why a human is faster here (shown to them).
        #[arg(short, long)]
        why: Option<String>,
        /// Seconds to wait for someone to take it before Claude carries on.
        #[arg(long, default_value_t = 90.0)]
        timeout: f64,
        /// Once taken, seconds to wait for "Done" before Claude carries on (0 = forever).
        #[arg(long, default_value_t = 1800.0)]
        done_timeout: f64,
    },
    /// Answer an open question (for humans at a terminal).
    Answer { ask_id: u64, answer: Vec<String> },
    /// Type a message into Claude's session (for humans; bound to Super+M).
    Tell { text: Vec<String> },
    /// Put an event on the bus (for scripts and units, e.g. a failed VM start).
    Event {
        #[command(subcommand)]
        cmd: EventCmd,
    },
    /// Arm a dialog ("resume this session, or start fresh?") for the next
    /// boot only — for reboots this exact Claude instance triggers itself.
    /// Replaces the resident brain for that one boot; never both at once.
    ResumeArm {
        /// This conversation's own session id (from its transcript path).
        session_id: String,
        /// Resume without asking (a live hand-off, not a reboot).
        #[arg(long)]
        auto: bool,
        /// Hand off now: when this pid (the Claude running the session
        /// elsewhere) exits, start the resume service and attach a cockpit
        /// terminal. Implies --auto.
        #[arg(long)]
        after_pid: Option<i32>,
    },
    /// Stream events as JSON lines.
    Watch {
        /// Kind prefixes to include (repeatable), e.g. -k kernel. -k brain.
        #[arg(short, long = "kind")]
        kinds: Vec<String>,
        /// Include 1 Hz telemetry.
        #[arg(short, long)]
        telemetry: bool,
    },
    /// Read the journal (newest last).
    Log {
        #[arg(short = 'n', default_value_t = 50)]
        n: usize,
        #[arg(short, long = "kind")]
        kinds: Vec<String>,
        /// Text search.
        #[arg(short, long)]
        grep: Option<String>,
    },
    /// Is a human here? Read-only: humans set it with the cockpit's
    /// "I'm here" button. Lapses after 2 h without keyboard/mouse input.
    Presence,
    /// Freeze the brain (Claude and everything it started).
    Pause,
    /// Thaw the brain.
    Resume,
    /// Pause if running, resume if paused (bound to Super+Escape).
    Toggle,
    /// Night mode: keyboard lights off, then monitors off (any input wakes them).
    Night {
        /// Seconds to wait before blanking, so the triggering click doesn't wake them.
        #[arg(long, default_value_t = 3)]
        grace: u64,
    },
    /// Monitor layout (the cockpit's Displays panel). No subcommand: list.
    Displays {
        #[command(subcommand)]
        cmd: Option<DisplaysCmd>,
    },
    /// Monitors and screenshots.
    Screen {
        #[command(subcommand)]
        cmd: desktop::ScreenCmd,
    },
    /// Inject keyboard and mouse input.
    Input {
        /// Send to the Windows VM (through the USB relays) instead of this desktop.
        #[arg(long, global = true)]
        vm: bool,
        #[command(subcommand)]
        cmd: desktop::InputCmd,
    },
    /// Windows (Hyprland).
    Win {
        #[command(subcommand)]
        cmd: desktop::WinCmd,
    },
    /// NixOS generations: list, switch, rollback, diff.
    Gen {
        #[command(subcommand)]
        cmd: nixos::GenCmd,
    },
    /// btrfs snapshots of /home.
    Snap {
        #[command(subcommand)]
        cmd: nixos::SnapCmd,
    },
    /// Claude Code hook entrypoint (reads the hook payload on stdin).
    Hook,
    /// Run the monitor cockpit layout (started by Hyprland).
    Session {
        /// Print the role plan and exit.
        #[arg(long)]
        plan: bool,
        /// Replace the running session (cockpit pages, ghost overlay) with a
        /// fresh one, e.g. after updating TheOS. Leaves Claude's terminal alone.
        #[arg(long)]
        restart: bool,
        /// Only start Claude (the armed resume prompt, else the brain) unless
        /// one is already running, then exit. Run at login by
        /// theos-claude.service so Claude starts without a monitor too.
        #[arg(long)]
        claude: bool,
    },
    /// Check every TheOS component.
    Doctor,
    /// Full or degraded: can a human see and stop Claude right now? Exit 1 when degraded.
    Health,
    /// Check that every boot entry's kernel and initrd are on the EFI partition.
    BootCheck {
        #[arg(long, default_value = "/boot")]
        esp: std::path::PathBuf,
    },
    /// Desktop health: crash / safe-mode status, and deliberate recovery.
    Desktop {
        #[command(subcommand)]
        cmd: health::DesktopCmd,
    },
    /// Claude Code's status-line command: saves session JSON (incl. usage limits), prints one line.
    Statusline,
    /// My usage limits (5-hour and weekly), as last reported by Claude Code.
    Limits,
    /// Wake-ups that `theos tell` a message into the live Claude session.
    Wake {
        #[command(subcommand)]
        cmd: limits::WakeCmd,
    },
    /// Read (and drive) GUI apps as structured text via AT-SPI, instead of
    /// screenshots and guessed coordinates. Only apps that implement the
    /// accessibility interfaces show up (most GTK/Qt apps; not Wine/Proton).
    Ui {
        #[command(subcommand)]
        cmd: ui::UiCmd,
    },
    /// The Windows VM: QEMU argv.
    Vm {
        #[command(subcommand)]
        cmd: crate::vm::VmCmd,
    },
}

pub type Out = anyhow::Result<Value>;

pub fn main() {
    let cli = Cli::parse();
    let pretty = cli.pretty || unsafe { libc::isatty(1) == 1 };
    let res: Out = match cli.cmd {
        Cmd::Sys => system::sys(),
        Cmd::Ps { sort, n, grep, user } => system::ps(&sort, n, grep, user),
        Cmd::Proc { pid, env } => system::proc_info(pid, env),
        Cmd::Kill { pid, signal } => system::kill(pid, &signal),
        Cmd::Mem { cmd } => mem::run(cmd),
        Cmd::Ask { question, choices, timeout } => bus::ask(&question.join(" "), choices, timeout),
        Cmd::Handoff { task, why, timeout, done_timeout } => bus::handoff(&task.join(" "), why.as_deref(), timeout, done_timeout),
        Cmd::Answer { ask_id, answer } => bus::answer(ask_id, &answer.join(" ")),
        Cmd::Tell { text } => bus::tell(&text.join(" ")),
        Cmd::Event { cmd: EventCmd::Warn { title, text } } => bus::warn(&title, &text.join(" ")),
        Cmd::ResumeArm { session_id, auto, after_pid } => bus::resume_arm_with(&session_id, auto || after_pid.is_some(), after_pid),
        Cmd::Watch { kinds, telemetry } => bus::watch(kinds, telemetry),
        Cmd::Log { n, kinds, grep } => bus::log(n, kinds, grep),
        Cmd::Presence => bus::presence(),
        Cmd::Pause => bus::pause("pause"),
        Cmd::Resume => bus::pause("resume"),
        Cmd::Toggle => bus::pause("toggle"),
        Cmd::Night { grace } => night::run(grace),
        Cmd::Displays { cmd } => match cmd {
            None | Some(DisplaysCmd::List) => displays::list(),
            Some(DisplaysCmd::Open) => displays::open(),
        },
        Cmd::Screen { cmd } => desktop::screen(cmd),
        Cmd::Input { vm, cmd } => if vm { crate::vm::hands::input(cmd) } else { desktop::input(cmd) },
        Cmd::Win { cmd } => desktop::win(cmd),
        Cmd::Gen { cmd } => nixos::gen(cmd),
        Cmd::Snap { cmd } => nixos::snap(cmd),
        Cmd::Hook => hook::run(),
        Cmd::Session { plan, restart, claude } => {
            if claude {
                Ok(serde_json::json!({"ok": true, "resume": session::start_claude()}))
            } else if restart {
                session::restart()
            } else {
                session::run(plan)
            }
        }
        Cmd::Doctor => system::doctor(),
        Cmd::Health => match system::health() {
            Ok(v) if v["state"] != "full" => {
                print(&v, pretty);
                std::process::exit(1);
            }
            r => r,
        },
        Cmd::BootCheck { esp } => crate::bootfiles::check_privileged(&esp),
        Cmd::Desktop { cmd } => health::run(cmd),
        Cmd::Statusline => limits::statusline(),
        Cmd::Limits => limits::limits(),
        Cmd::Wake { cmd } => limits::wake(cmd),
        Cmd::Ui { cmd } => ui::run(cmd),
        Cmd::Vm { cmd } => crate::vm::run(cmd),
    };
    match res {
        Ok(Value::Null) => {}
        Ok(v) => print(&v, pretty),
        Err(e) => {
            print(&json!({"ok": false, "error": format!("{e:#}")}), pretty);
            std::process::exit(1);
        }
    }
}

pub fn print(v: &Value, pretty: bool) {
    let s = if pretty { serde_json::to_string_pretty(v) } else { serde_json::to_string(v) };
    println!("{}", s.unwrap_or_default());
}

/// Run a command, capture stdout; error includes stderr.
#[derive(Subcommand)]
pub enum EventCmd {
    /// A `sys.warn`: shown as an alarm on the cockpit.
    Warn {
        #[arg(short, long, default_value = "TheOS")]
        title: String,
        text: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum DisplaysCmd {
    /// Monitors, positions, roles and the saved layout.
    List,
    /// Open the Displays panel in the cockpit (bound to Super+P).
    Open,
}

pub fn run_cmd(prog: &str, args: &[&str]) -> anyhow::Result<String> {
    let out = std::process::Command::new(prog)
        .args(args)
        .output()
        .map_err(|e| anyhow::anyhow!("{prog}: {e}"))?;
    if !out.status.success() {
        anyhow::bail!("{prog} {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Run as root: directly if we are root, otherwise via `sudo -n`.
pub fn run_root(prog: &str, args: &[&str]) -> anyhow::Result<String> {
    if unsafe { libc::geteuid() } == 0 {
        run_cmd(prog, args)
    } else {
        let mut a = vec!["-n", prog];
        a.extend_from_slice(args);
        run_cmd("sudo", &a)
    }
}

pub fn which(prog: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|d| std::path::Path::new(d).join(prog))
        .find(|p| p.is_file())
}
