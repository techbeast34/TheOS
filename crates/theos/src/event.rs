use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One thing that happened. Everything shown on the monitors and written to
/// the journal is an `Event`.
///
/// `kind` is a dotted name. Prefixes in use:
/// - `brain.*`  Claude Code lifecycle (prompt, tool.pre, tool.post, text, thinking, stop)
/// - `say`      narration from Claude to the humans
/// - `ask.*`    questions for the humans and their answers
/// - `act.*`    actions taken through the `theos` CLI
/// - `kernel.*` eBPF events (exec, exit, connect, oom)
/// - `human.*`  things humans did (message, pause)
/// - `sys.*`    daemon lifecycle and warnings
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Event {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub ts: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub data: Value,
    /// Unix uid of the process that emitted the event, stamped by the daemon
    /// from the socket's peer credentials (never trusted from the client).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
}

impl Event {
    pub fn new(kind: impl Into<String>) -> Self {
        Event { kind: kind.into(), ..Default::default() }
    }
    pub fn title(mut self, t: impl Into<String>) -> Self {
        self.title = t.into();
        self
    }
    pub fn text(mut self, t: impl Into<String>) -> Self {
        self.text = t.into();
        self
    }
    pub fn data(mut self, d: Value) -> Self {
        self.data = d;
        self
    }
    /// True if `kind` matches any of the prefixes (empty list matches all).
    pub fn matches(&self, prefixes: &[String]) -> bool {
        prefixes.is_empty() || prefixes.iter().any(|p| self.kind.starts_with(p.as_str()))
    }
}

pub fn now_ts() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// Shorten a string for display, on a char boundary, with an ellipsis.
pub fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_matching() {
        let e = Event::new("kernel.exec");
        assert!(e.matches(&[]));
        assert!(e.matches(&["kernel.".into()]));
        assert!(!e.matches(&["brain.".into(), "say".into()]));
    }

    #[test]
    fn clip_is_char_safe() {
        assert_eq!(clip("héllo wörld", 6), "héllo…");
        assert_eq!(clip("short", 10), "short");
    }

    #[test]
    fn roundtrip_omits_empty() {
        let e = Event::new("say").text("hi");
        let s = serde_json::to_string(&e).unwrap();
        assert!(!s.contains("title"));
        assert!(!s.contains("data"));
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e);
    }
}
