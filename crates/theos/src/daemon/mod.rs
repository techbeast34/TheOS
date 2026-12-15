//! theosd: the event hub. Owns the journal, the sensors and the cockpit.

pub mod brain;
pub mod bridge;
pub mod desktop;
pub mod http;
pub mod humaninput;
pub mod kernel;
pub mod memmap;
pub mod presence;
pub mod telemetry;
pub mod transcript;
pub mod unix;

use crate::event::{now_ts, Event};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot, watch};

const HISTORY: usize = 5000;
pub const TELEMETRY_HISTORY: usize = 120;

pub type PauseBackend = Box<dyn Fn(&str) -> Result<bool> + Send + Sync>;

pub struct Hub {
    next_id: AtomicU64,
    history: Mutex<VecDeque<Arc<Event>>>,
    pub events: broadcast::Sender<Arc<Event>>,
    pub telemetry: watch::Sender<Arc<Value>>,
    pub telemetry_history: Mutex<VecDeque<Arc<Value>>>,
    asks: Mutex<HashMap<u64, (Arc<Event>, oneshot::Sender<Value>)>>,
    pub paused: AtomicBool,
    /// When a human last touched a physical mouse or keyboard (unix ms; 0 = never seen).
    pub last_human_ms: AtomicU64,
    /// Like `last_human_ms`, but only for input the USB relay saw on the real devices
    /// (`usbrelay:*` sources). Guest software can't fake it; the Bridge's gate reads it.
    pub last_relay_human_ms: AtomicU64,
    /// When the Bridge gate last warned (unix ms), to debounce.
    pub bridge_warn_ms: AtomicU64,
    /// Replaces `brain::set_paused` (tests: a fake that records calls, never touching a cgroup).
    pause_backend: Mutex<Option<PauseBackend>>,
    /// The Windows app's `/eyes` websocket, when connected (a request/response channel: see `Hub::eyes_request`).
    pub eyes: Mutex<Option<Arc<bridge::EyesLink>>>,
    /// When a human marked themselves present (unix ms; 0 = not marked). See `presence`.
    pub present_since_ms: AtomicU64,
    /// Live cockpit sessions (every cockpit page and Desk Companion): screens that can
    /// show an approval question. The guard reads it from `state()`. See `ScreenGuard`.
    pub screens: AtomicUsize,
    journal: Mutex<Journal>,
    transcripts: Mutex<HashSet<PathBuf>>,
}

/// Counts one screen while it lives: created when a cockpit session starts, dropped
/// on every way it ends (including errors), so `Hub.screens` can't drift.
pub struct ScreenGuard(Arc<Hub>);

impl ScreenGuard {
    pub fn new(hub: Arc<Hub>) -> ScreenGuard {
        hub.screens.fetch_add(1, Ordering::Relaxed);
        ScreenGuard(hub)
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        self.0.screens.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Hub {
    pub fn new(journal_dir: PathBuf) -> Arc<Self> {
        let (events, _) = broadcast::channel(4096);
        let (telemetry, _) = watch::channel(Arc::new(Value::Null));
        Arc::new(Hub {
            next_id: AtomicU64::new(1),
            history: Mutex::new(VecDeque::with_capacity(HISTORY)),
            events,
            telemetry,
            telemetry_history: Mutex::new(VecDeque::with_capacity(TELEMETRY_HISTORY)),
            asks: Mutex::new(HashMap::new()),
            paused: AtomicBool::new(false),
            last_human_ms: AtomicU64::new(0),
            last_relay_human_ms: AtomicU64::new(0),
            bridge_warn_ms: AtomicU64::new(0),
            pause_backend: Mutex::new(None),
            eyes: Mutex::new(None),
            present_since_ms: AtomicU64::new(0),
            screens: AtomicUsize::new(0),
            journal: Mutex::new(Journal::new(journal_dir)),
            transcripts: Mutex::new(HashSet::new()),
        })
    }

    /// Pause, resume or toggle the brain ("pause" | "resume" | "toggle").
    pub fn pause(&self, op: &str, uid: Option<u32>) -> Result<bool> {
        if let Some(b) = self.pause_backend.lock().unwrap().as_ref() {
            return b(op);
        }
        brain::set_paused(self, op, uid)
    }

    pub fn set_pause_backend(&self, b: PauseBackend) {
        *self.pause_backend.lock().unwrap() = Some(b);
    }

    /// One request to the Windows Bridge app over `/eyes` (one at a time).
    pub async fn eyes_request(&self, req: theos_bridge_proto::EyesReq, timeout: Duration) -> Result<theos_bridge_proto::EyesResp> {
        let link = self.eyes.lock().unwrap().clone();
        match link {
            Some(l) => l.request(req, timeout).await,
            None => anyhow::bail!("Bridge not connected"),
        }
    }

    /// Stamp, journal and broadcast an event.
    pub fn emit(&self, mut ev: Event) -> Arc<Event> {
        ev.id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if ev.ts.is_empty() {
            ev.ts = now_ts();
        }
        let ev = Arc::new(ev);
        {
            let mut h = self.history.lock().unwrap();
            if h.len() == HISTORY {
                h.pop_front();
            }
            h.push_back(ev.clone());
        }
        if let Err(e) = self.journal.lock().unwrap().write(&ev) {
            eprintln!("theosd: journal write failed: {e}");
        }
        let _ = self.events.send(ev.clone());
        ev
    }

    pub fn history(&self, n: usize, kinds: &[String]) -> Vec<Arc<Event>> {
        let h = self.history.lock().unwrap();
        let mut v: Vec<_> = h.iter().rev().filter(|e| e.matches(kinds)).take(n).cloned().collect();
        v.reverse();
        v
    }

    pub fn publish_telemetry(&self, t: Value) {
        let t = Arc::new(t);
        {
            let mut h = self.telemetry_history.lock().unwrap();
            if h.len() == TELEMETRY_HISTORY {
                h.pop_front();
            }
            h.push_back(t.clone());
        }
        self.telemetry.send_replace(t);
    }

    pub fn open_asks(&self) -> Vec<Arc<Event>> {
        let mut v: Vec<_> = self.asks.lock().unwrap().values().map(|(e, _)| e.clone()).collect();
        v.sort_by_key(|e| e.id);
        v
    }

    pub fn state(&self) -> Value {
        json!({
            "paused": self.paused.load(Ordering::Relaxed),
            "presence": self.presence(),
            "asks": self.open_asks(),
            "screens": self.screens.load(Ordering::Relaxed),
            "telemetry": *self.telemetry.borrow().clone(),
        })
    }

    /// Put a question to the humans and wait for an answer.
    pub async fn ask(&self, question: String, choices: Vec<String>, from_uid: Option<u32>, timeout: Option<Duration>) -> Result<Value> {
        let (tx, rx) = oneshot::channel();
        let mut ev = Event::new("ask.open")
            .title("Claude is asking")
            .text(question.clone())
            .data(json!({"question": question, "choices": choices}));
        ev.uid = from_uid;
        // Hold the lock across emit so an instant answer can't race the insert.
        let ev = {
            let mut asks = self.asks.lock().unwrap();
            let ev = self.emit(ev);
            asks.insert(ev.id, (ev.clone(), tx));
            ev
        };
        let res = match timeout {
            Some(t) => tokio::time::timeout(t, rx).await.ok(),
            None => Some(rx.await),
        };
        match res {
            Some(Ok(answer)) => Ok(answer),
            _ => {
                self.asks.lock().unwrap().remove(&ev.id);
                self.emit(Event::new("ask.timeout").text(&ev.text).data(json!({"ask_id": ev.id})));
                anyhow::bail!("no human answered in time")
            }
        }
    }

    pub fn answer(&self, ask_id: u64, answer: &str, by: &str, uid: Option<u32>) -> Result<()> {
        let (q, tx) = self
            .asks
            .lock()
            .unwrap()
            .remove(&ask_id)
            .ok_or_else(|| anyhow::anyhow!("no open question with id {ask_id}"))?;
        let reply = json!({"ask_id": ask_id, "answer": answer, "by": by});
        let mut ev = Event::new("ask.answer")
            .title(format!("Answered by {by}"))
            .text(format!("{} → {}", q.text, answer))
            .data(reply.clone());
        ev.uid = uid;
        self.emit(ev);
        let _ = tx.send(reply);
        Ok(())
    }

    /// Start tailing a Claude Code transcript (once per path).
    pub fn watch_transcript(self: &Arc<Self>, path: &str) {
        let p = PathBuf::from(path);
        // Only Claude Code transcripts; theosd is root and must not become a
        // way to display arbitrary files.
        let ok = p.extension().is_some_and(|e| e == "jsonl")
            && p.components().any(|c| c.as_os_str() == ".claude")
            && !path.contains("..");
        if ok && self.transcripts.lock().unwrap().insert(p.clone()) {
            tokio::spawn(transcript::tail(self.clone(), p));
        }
    }
}

/// Daily append-only JSONL files.
struct Journal {
    dir: PathBuf,
    day: String,
    file: Option<File>,
}

impl Journal {
    fn new(dir: PathBuf) -> Self {
        Journal { dir, day: String::new(), file: None }
    }

    fn write(&mut self, ev: &Event) -> std::io::Result<()> {
        let day = ev.ts.get(..10).unwrap_or("unknown").to_string();
        if self.file.is_none() || day != self.day {
            std::fs::create_dir_all(&self.dir)?;
            let path = self.dir.join(format!("{day}.jsonl"));
            let fresh = !path.exists();
            self.file = Some(OpenOptions::new().create(true).append(true).open(&path)?);
            if fresh {
                // Best effort: mark append-only. Root can undo this, but it
                // has to be a deliberate act (and the guard flags it).
                let _ = std::process::Command::new("chattr").arg("+a").arg(&path).output();
            }
            self.day = day;
        }
        let f = self.file.as_mut().unwrap();
        let mut line = serde_json::to_vec(ev)?;
        line.push(b'\n');
        f.write_all(&line)
    }
}

pub fn journal_files() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(crate::paths::journal_dir())
        .map(|d| d.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "jsonl")).collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// Run the daemon until killed.
pub async fn run() -> Result<()> {
    let hub = Hub::new(crate::paths::journal_dir());
    hub.emit(Event::new("sys.start").title("theosd started").data(json!({"version": env!("CARGO_PKG_VERSION")})));

    tokio::spawn(telemetry::run(hub.clone()));
    tokio::spawn(kernel::run(hub.clone()));
    tokio::spawn(desktop::run(hub.clone()));
    tokio::spawn(humaninput::run(hub.clone()));
    tokio::spawn(presence::run(hub.clone()));
    let unix = tokio::spawn(unix::serve(hub.clone()));
    let http = tokio::spawn(http::serve(hub.clone()));
    // The Windows VM's Bridge: only when this boot has a VM (the windows-vm specialisation).
    if std::path::Path::new(crate::vm::CONFIG_PATH).exists() {
        let bridge_hub = hub.clone();
        tokio::spawn(async move {
            if let Err(e) = bridge::serve(bridge_hub).await {
                eprintln!("theosd: bridge listener stopped: {e:#}");
            }
        });
    }

    tokio::select! {
        r = unix => r??,
        r = http => r??,
        _ = tokio::signal::ctrl_c() => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screens_count_live_sessions() {
        let d = tempfile::tempdir().unwrap();
        let hub = Hub::new(d.path().into());
        assert_eq!(hub.state()["screens"], 0);
        let a = ScreenGuard::new(hub.clone());
        let b = ScreenGuard::new(hub.clone());
        assert_eq!(hub.state()["screens"], 2);
        drop(a);
        assert_eq!(hub.state()["screens"], 1);
        drop(b);
        assert_eq!(hub.state()["screens"], 0);
    }

    #[tokio::test]
    async fn emit_journal_history() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().to_path_buf());
        let mut rx = hub.events.subscribe();
        let a = hub.emit(Event::new("brain.text").text("hello"));
        let b = hub.emit(Event::new("kernel.exec").text("ls"));
        assert_eq!(b.id, a.id + 1);
        assert_eq!(rx.recv().await.unwrap().text, "hello");
        assert_eq!(hub.history(10, &["kernel.".into()]).len(), 1);
        let files: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(files.len(), 1);
        let body = std::fs::read_to_string(files[0].as_ref().unwrap().path()).unwrap();
        assert_eq!(body.lines().count(), 2);
    }

    #[tokio::test]
    async fn ask_and_answer() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().to_path_buf());
        let h2 = hub.clone();
        let task = tokio::spawn(async move { h2.ask("Proceed?".into(), vec!["yes".into(), "no".into()], None, None).await });
        // Wait until the question is open, then answer it.
        let id = loop {
            if let Some(e) = hub.open_asks().first() {
                break e.id;
            }
            tokio::task::yield_now().await;
        };
        assert!(hub.answer(id + 99, "x", "test", None).is_err());
        hub.answer(id, "yes", "test", None).unwrap();
        let reply = task.await.unwrap().unwrap();
        assert_eq!(reply["answer"], "yes");
        assert!(hub.open_asks().is_empty());
    }

    #[tokio::test]
    async fn ask_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().to_path_buf());
        let r = hub.ask("?".into(), vec![], None, Some(Duration::from_millis(20))).await;
        assert!(r.is_err());
        assert!(hub.open_asks().is_empty());
        assert_eq!(hub.history(1, &[]).first().unwrap().kind, "ask.timeout");
    }

    #[test]
    fn transcript_paths_are_restricted() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let hub = Hub::new(dir.path().to_path_buf());
            hub.watch_transcript("/etc/shadow");
            hub.watch_transcript("/home/claude/.claude/../../etc/x.jsonl");
            assert!(hub.transcripts.lock().unwrap().is_empty());
            hub.watch_transcript("/home/claude/.claude/projects/p/abc.jsonl");
            assert_eq!(hub.transcripts.lock().unwrap().len(), 1);
        });
    }
}
