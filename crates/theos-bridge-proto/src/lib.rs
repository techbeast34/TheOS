//! Messages on the Bridge's `/eyes` websocket. theosd sends an [`EyesRequest`]
//! as one text frame; the Windows app answers with one [`EyesReply`] text frame
//! carrying the same `id`. The app runs one request at a time: a request that
//! arrives while another runs gets `Err("busy")`, and a request that takes
//! longer than 30 s gets `Err("timed out")`. Replies to requests the host has
//! given up on can still arrive later; match them by `id` and drop them.
//!
//! The JSON, by example:
//!
//! ```text
//! requests  {"id":1,"req":{"type":"shot","scale":0.5}}
//!           {"id":2,"req":{"type":"ui_tree","max_depth":8}}         // depth clamped to 64
//!           {"id":3,"req":{"type":"invoke","path":"0/3/1","action":"invoke"}}   // invoke | toggle | select | focus
//!           {"id":4,"req":{"type":"cursor"}}
//!           {"id":5,"req":{"type":"foreground"}}
//! replies   {"id":1,"resp":{"type":"png","data":{"png":"<base64 PNG>","origin":[-1920,0],"size":[4480,1440],"scale":0.5}}}
//!           {"id":2,"resp":{"type":"tree","data":{"name":…,"role":…,"rect":[x,y,w,h],"path":"0/3","children":[…]}}}
//!           {"id":4,"resp":{"type":"cursor","data":{"x":-1920,"y":40}}}          // virtual-screen pixels
//!           {"id":5,"resp":{"type":"foreground","data":{"exe":"notepad.exe"}}}
//!           {"id":3,"resp":{"type":"ok"}}
//!           {"id":3,"resp":{"type":"err","data":"no element at 0/9"}}
//! ```
//!
//! A tree cut short (node cap or the 10 s walk deadline) has `"truncated": true`
//! on its root. `path` is a UI Automation element's index path from the desktop
//! root (child indices in the control view, joined with `/`; `""` is the root).
//! A request that doesn't parse is answered with the `id` it carried, or 0.
//!
//! A PNG pixel (ix, iy) is the virtual-screen point
//! `(origin[0] + ix / scale, origin[1] + iy / scale)`: the virtual screen's
//! top-left can be negative (a monitor left of or above the primary), and
//! `scale` is the effective one (the app may lower the requested scale so the
//! frame stays under the websocket limit).

use serde::{Deserialize, Serialize};

/// A request on the wire: `{"id": …, "req": {…}}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EyesRequest {
    pub id: u64,
    pub req: EyesReq,
}

/// A reply on the wire: `{"id": <the request's id>, "resp": {…}}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EyesReply {
    pub id: u64,
    pub resp: EyesResp,
}

/// The `id` of a request frame, even one whose `req` doesn't parse (0 if none).
pub fn request_id(frame: &str) -> u64 {
    serde_json::from_str::<serde_json::Value>(frame).ok().and_then(|v| v.get("id")?.as_u64()).unwrap_or(0)
}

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
    /// The image name (e.g. `notepad.exe`) of the process owning the foreground window.
    Foreground,
}

/// The Windows app's answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum EyesResp {
    Png {
        #[serde(with = "b64")]
        png: Vec<u8>,
        /// Virtual-screen position of the image's top-left pixel (may be negative).
        origin: [i32; 2],
        /// Virtual-screen size the image covers, in unscaled pixels.
        size: [u32; 2],
        /// Image pixels per virtual-screen pixel (the effective scale).
        scale: f32,
    },
    Tree(serde_json::Value),
    Cursor { x: i32, y: i32 },
    Foreground { exe: String },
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
            (EyesReq::Foreground, json!({"type": "foreground"})),
        ];
        for (req, wire) in cases {
            assert_eq!(serde_json::to_value(&req).unwrap(), wire);
            assert_eq!(serde_json::from_value::<EyesReq>(wire).unwrap(), req);
        }
    }

    #[test]
    fn png_base64_roundtrip_with_geometry() {
        let bytes = vec![0x89, b'P', b'N', b'G', 0, 255, 10];
        let reply = EyesReply { id: 3, resp: EyesResp::Png { png: bytes.clone(), origin: [-1920, -40], size: [4480, 1480], scale: 0.5 } };
        let v = serde_json::to_value(&reply).unwrap();
        assert_eq!(v, json!({"id": 3, "resp": {"type": "png", "data": {"png": "iVBORwD/Cg==", "origin": [-1920, -40], "size": [4480, 1480], "scale": 0.5}}}));
        assert_eq!(serde_json::from_value::<EyesReply>(v).unwrap(), reply);
        assert!(serde_json::from_value::<EyesResp>(json!({"type": "png", "data": {"png": "not base64!", "origin": [0, 0], "size": [1, 1], "scale": 1.0}})).is_err());
    }

    #[test]
    fn foreground_roundtrip() {
        let v = serde_json::to_value(EyesResp::Foreground { exe: "notepad.exe".into() }).unwrap();
        assert_eq!(v, json!({"type": "foreground", "data": {"exe": "notepad.exe"}}));
        assert_eq!(serde_json::from_value::<EyesResp>(v).unwrap(), EyesResp::Foreground { exe: "notepad.exe".into() });
    }

    #[test]
    fn request_envelope_carries_the_id() {
        let r = EyesRequest { id: 42, req: EyesReq::Shot { scale: 0.25 } };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v, json!({"id": 42, "req": {"type": "shot", "scale": 0.25}}));
        assert_eq!(serde_json::from_value::<EyesRequest>(v).unwrap(), r);
        // An id is required.
        assert!(serde_json::from_value::<EyesRequest>(json!({"req": {"type": "cursor"}})).is_err());
    }

    #[test]
    fn reply_envelope_echoes_the_id() {
        let r = EyesReply { id: u64::MAX, resp: EyesResp::Err("timed out".into()) };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v, json!({"id": u64::MAX, "resp": {"type": "err", "data": "timed out"}}));
        assert_eq!(serde_json::from_value::<EyesReply>(v).unwrap(), r);
    }

    #[test]
    fn request_id_is_recovered_from_a_bad_request() {
        assert_eq!(request_id(r#"{"id": 9, "req": {"type": "nope"}}"#), 9);
        assert_eq!(request_id("not json"), 0);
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
