//! Messages on the Bridge's `/eyes` websocket. theosd sends an [`EyesReq`] as one
//! text frame; the Windows app answers with one [`EyesResp`] text frame. One
//! request at a time: the reply is to the last request sent.
//!
//! The JSON, by example:
//!
//! ```text
//! requests  {"type":"shot","scale":0.5}
//!           {"type":"ui_tree","max_depth":8}
//!           {"type":"invoke","path":"0/3/1","action":"invoke"}   // invoke | toggle | select | focus
//!           {"type":"cursor"}
//! replies   {"type":"png","data":"<base64 PNG>"}
//!           {"type":"tree","data":{"name":…,"role":…,"rect":[x,y,w,h],"path":"0/3","children":[…]}}
//!           {"type":"cursor","data":{"x":-1920,"y":40}}                   // virtual-screen pixels
//!           {"type":"ok"}
//!           {"type":"err","data":"no element at 0/9"}
//! ```
//!
//! `path` is a UI Automation element's index path from the desktop root
//! (child indices in the control view, joined with `/`; `""` is the root).

use serde::{Deserialize, Serialize};

/// The host's question to the Windows app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EyesReq {
    /// A screenshot of every output, composited into one PNG, scaled by `scale` (0 < scale <= 1).
    Shot { scale: f32 },
    /// The UI Automation control-view tree, at most `max_depth` levels below the desktop.
    UiTree { max_depth: u32 },
    /// Run a UIA pattern (`action`) on the element at `path`.
    Invoke { path: String, action: String },
    /// The mouse cursor, in virtual-screen coordinates.
    Cursor,
}

/// The Windows app's answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum EyesResp {
    Png(#[serde(with = "b64")] Vec<u8>),
    Tree(serde_json::Value),
    Cursor { x: i32, y: i32 },
    Ok,
    Err(String),
}

/// PNG bytes travel as standard base64 (with padding).
mod b64 {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(d)?;
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn eyes_req_roundtrip() {
        let cases = [
            (EyesReq::Shot { scale: 0.5 }, json!({"type": "shot", "scale": 0.5})),
            (EyesReq::UiTree { max_depth: 8 }, json!({"type": "ui_tree", "max_depth": 8})),
            (EyesReq::Invoke { path: "0/3/1".into(), action: "invoke".into() }, json!({"type": "invoke", "path": "0/3/1", "action": "invoke"})),
            (EyesReq::Cursor, json!({"type": "cursor"})),
        ];
        for (req, wire) in cases {
            assert_eq!(serde_json::to_value(&req).unwrap(), wire);
            assert_eq!(serde_json::from_value::<EyesReq>(wire).unwrap(), req);
        }
    }

    #[test]
    fn png_base64_roundtrip() {
        let bytes = vec![0x89, b'P', b'N', b'G', 0, 255, 10];
        let v = serde_json::to_value(EyesResp::Png(bytes.clone())).unwrap();
        assert_eq!(v, json!({"type": "png", "data": "iVBORwD/Cg=="}));
        assert_eq!(serde_json::from_value::<EyesResp>(v).unwrap(), EyesResp::Png(bytes));
        assert!(serde_json::from_value::<EyesResp>(json!({"type": "png", "data": "not base64!"})).is_err());
    }

    #[test]
    fn cursor_roundtrip() {
        let v = serde_json::to_value(EyesResp::Cursor { x: -1920, y: 40 }).unwrap();
        assert_eq!(v, json!({"type": "cursor", "data": {"x": -1920, "y": 40}}));
        assert_eq!(serde_json::from_value::<EyesResp>(v).unwrap(), EyesResp::Cursor { x: -1920, y: 40 });
    }

    #[test]
    fn other_responses_roundtrip() {
        let cases = [
            (EyesResp::Tree(json!({"name": "Desktop", "children": []})), json!({"type": "tree", "data": {"name": "Desktop", "children": []}})),
            (EyesResp::Ok, json!({"type": "ok"})),
            (EyesResp::Err("no such element".into()), json!({"type": "err", "data": "no such element"})),
        ];
        for (resp, wire) in cases {
            assert_eq!(serde_json::to_value(&resp).unwrap(), wire);
            assert_eq!(serde_json::from_value::<EyesResp>(wire).unwrap(), resp);
        }
    }
}
