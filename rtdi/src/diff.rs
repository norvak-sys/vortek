//! Deterministic semantic digest and change classification.
//!
//! Uses FNV-1a 64 over a canonical, length-prefixed representation. The digest is
//! stable across runs and Rust versions (unlike `DefaultHasher`), so RD01 and tests
//! can compare snapshots.

use crate::contract::{ForegroundWindow, UiElement};

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

#[derive(Clone)]
struct Hasher(u64);

impl Hasher {
    fn new() -> Self {
        Self(FNV_OFFSET)
    }
    fn bytes(&mut self, data: &[u8]) {
        for b in data {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
    }
    fn u64(&mut self, value: u64) {
        self.bytes(&value.to_le_bytes());
    }
    fn i32(&mut self, value: i32) {
        self.bytes(&value.to_le_bytes());
    }
    fn opt_str(&mut self, value: Option<&str>) {
        match value {
            Some(s) => {
                self.bytes(&[1]);
                self.u64(s.len() as u64);
                self.bytes(s.as_bytes());
            }
            None => self.bytes(&[0]),
        }
    }
    fn text(&mut self, value: &str) {
        self.u64(value.len() as u64);
        self.bytes(value.as_bytes());
    }
    fn finish(&self) -> String {
        format!("{:016x}", self.0)
    }
}

/// Canonical digest of foreground window and semantic element list.
pub fn semantic_digest(foreground: Option<&ForegroundWindow>, elements: &[UiElement]) -> String {
    let mut h = Hasher::new();
    h.bytes(b"vortek.rtdi.semantic.v1");
    match foreground {
        Some(fg) => {
            h.bytes(&[1]);
            h.u64(fg.hwnd);
            h.text(&fg.title);
            h.opt_str(fg.class_name.as_deref());
            h.u64(u64::from(fg.pid));
            h.opt_str(fg.process_name.as_deref());
            h.bytes(&[u8::from(fg.visible)]);
        }
        None => h.bytes(&[0]),
    }
    h.u64(elements.len() as u64);
    for e in elements {
        h.u64(u64::from(e.index));
        h.bytes(&[e.depth]);
        h.u64(u64::from(e.control_type));
        h.text(&e.role);
        h.text(&e.name);
        h.opt_str(e.automation_id.as_deref());
        h.opt_str(e.class_name.as_deref());
        match e.bounds {
            Some(r) => {
                h.bytes(&[1]);
                h.i32(r.left);
                h.i32(r.top);
                h.i32(r.right);
                h.i32(r.bottom);
            }
            None => h.bytes(&[0]),
        }
        h.bytes(&[u8::from(e.enabled), u8::from(e.offscreen), u8::from(e.is_password)]);
    }
    h.finish()
}

/// True if the semantic content differs (digest mismatch).
pub fn semantic_changed(previous_digest: &str, current_digest: &str) -> bool {
    previous_digest != current_digest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::Rect;

    fn element(name: &str) -> UiElement {
        UiElement {
            index: 0,
            depth: 1,
            control_type: 50000,
            role: "Button".into(),
            name: name.into(),
            automation_id: None,
            class_name: None,
            bounds: Some(Rect {
                left: 0,
                top: 0,
                right: 10,
                bottom: 10,
            }),
            enabled: true,
            offscreen: false,
            is_password: false,
            runtime_id: None,
            has_focus: false,
        }
    }

    #[test]
    fn digest_is_stable_and_sensitive() {
        let a = semantic_digest(None, &[element("OK")]);
        let b = semantic_digest(None, &[element("OK")]);
        let c = semantic_digest(None, &[element("Cancel")]);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 16);
        assert!(semantic_changed(&a, &c));
        assert!(!semantic_changed(&a, &b));
    }

    #[test]
    fn digest_distinguishes_empty_and_boundaries() {
        let empty = semantic_digest(None, &[]);
        let one = semantic_digest(None, &[element("")]);
        assert_ne!(empty, one);
        // Length prefixing prevents "a"+"bc" == "ab"+"c" collisions.
        let ab_c = semantic_digest(None, &[element("a"), element("bc")]);
        let a_bc = semantic_digest(None, &[element("ab"), element("c")]);
        assert_ne!(ab_c, a_bc);
    }
}
