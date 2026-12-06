//! theosd hooks for the relay: pause toggle, human-input pings and `vm.usb` events.
//!
//! A dedicated thread owns the bus connection so the relay loop never blocks.
//! Messages are fire-and-forget: if theosd is unreachable they are dropped
//! (logged once until it comes back).

use crate::relay::Hooks;
use serde_json::{json, Value};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;
use theos::client::Bus;
use theos::event::Event;

pub enum Msg {
    Request(Value),
}

#[derive(Clone)]
pub struct BusHooks {
    tx: Sender<Msg>,
    source: String,
}

impl BusHooks {
    /// `name` identifies the relay in `human.input` events (`usbrelay:<name>`).
    pub fn spawn(name: &str) -> BusHooks {
        let (tx, rx) = channel();
        std::thread::Builder::new().name("usbrelay-bus".into()).spawn(move || pump(rx, |_| Bus::connect().map_err(|e| e.to_string()))).ok();
        BusHooks { tx, source: format!("usbrelay:{name}") }
    }

    /// A hook handle whose messages go to `tx` (tests).
    pub fn with_sender(tx: Sender<Msg>, name: &str) -> BusHooks {
        BusHooks { tx, source: format!("usbrelay:{name}") }
    }

    fn send(&self, v: Value) {
        let _ = self.tx.send(Msg::Request(v));
    }

    /// Best-effort `vm.usb` event.
    pub fn vm_usb(&self, title: &str, text: &str, vid: u16, pid: u16, state: &str) {
        let ev = Event::new("vm.usb").title(title).text(text).data(json!({
            "vid_pid": format!("{vid:04x}:{pid:04x}"), "state": state, "source": self.source,
        }));
        self.send(json!({"op": "emit", "event": ev}));
    }
}

impl Hooks for BusHooks {
    fn pause(&mut self) {
        self.send(json!({"op": "toggle"}));
    }
    fn human_input(&mut self) {
        self.send(json!({"op": "human_input", "source": self.source}));
    }
}

fn pump<C>(rx: Receiver<Msg>, mut connect: impl FnMut(()) -> Result<C, String>)
where
    C: BusLike,
{
    let mut conn: Option<C> = None;
    let mut warned = false;
    while let Ok(Msg::Request(req)) = rx.recv() {
        if conn.is_none() {
            match connect(()) {
                Ok(c) => {
                    conn = Some(c);
                    warned = false;
                }
                Err(e) => {
                    if !warned {
                        eprintln!("theos-usbrelay: theosd unreachable ({e}); dropping hook events");
                        warned = true;
                    }
                    continue;
                }
            }
        }
        if conn.as_mut().unwrap().call(&req).is_err() {
            conn = None; // reconnect on the next message
        }
    }
}

pub trait BusLike {
    fn call(&mut self, req: &Value) -> Result<(), String>;
}

impl BusLike for Bus {
    fn call(&mut self, req: &Value) -> Result<(), String> {
        Bus::call(self, req, Some(Duration::from_secs(2))).map(|_| ()).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn hooks_send_toggle_and_human_input() {
        let (tx, rx) = channel();
        let mut h = BusHooks::with_sender(tx, "kbd");
        h.pause();
        h.human_input();
        h.vm_usb("t", "x", 0x1038, 0x1612, "attached");
        let Msg::Request(a) = rx.recv().unwrap();
        let Msg::Request(b) = rx.recv().unwrap();
        let Msg::Request(c) = rx.recv().unwrap();
        assert_eq!(a, json!({"op": "toggle"}));
        assert_eq!(b, json!({"op": "human_input", "source": "usbrelay:kbd"}));
        assert_eq!(c["op"], "emit");
        assert_eq!(c["event"]["kind"], "vm.usb");
        assert_eq!(c["event"]["data"]["vid_pid"], "1038:1612");
    }

    struct Fake(Arc<Mutex<Vec<Value>>>);
    impl BusLike for Fake {
        fn call(&mut self, r: &Value) -> Result<(), String> {
            self.0.lock().unwrap().push(r.clone());
            Ok(())
        }
    }

    #[test]
    fn pump_drops_when_unreachable_then_recovers() {
        let (tx, rx) = channel();
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        let mut attempts = 0;
        let t = std::thread::spawn(move || {
            pump(rx, move |_| {
                attempts += 1;
                if attempts == 1 { Err("down".into()) } else { Ok(Fake(l.clone())) }
            })
        });
        tx.send(Msg::Request(json!({"n": 1}))).unwrap(); // dropped
        tx.send(Msg::Request(json!({"n": 2}))).unwrap();
        drop(tx);
        t.join().unwrap();
        assert_eq!(*log.lock().unwrap(), vec![json!({"n": 2})]);
    }
}
