//! JSON text exactly as Python's `json.dumps` writes it.
//!
//! The Python Freehand compares sha256 hashes of files it wrote (transcript.json against meta.json) and of requests
//! (the call trace). A session is shared between the Python and the Rust versions only when both write the same bytes,
//! so the separators, the string escapes and the float format follow CPython's `json` module.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// How a value is laid out: Python's `indent`, `separators` and `ensure_ascii`.
#[derive(Clone, Copy, Debug)]
pub struct Style {
    pub indent: Option<usize>,
    pub item_sep: &'static str,
    pub key_sep: &'static str,
    pub ensure_ascii: bool,
}

/// `json.dumps(v)`: separators ", " and ": ", non-ASCII escaped.
pub const DEFAULT: Style = Style { indent: None, item_sep: ", ", key_sep: ": ", ensure_ascii: true };
/// `json.dumps(v, ensure_ascii=False)`.
pub const UNICODE: Style = Style { indent: None, item_sep: ", ", key_sep: ": ", ensure_ascii: false };
/// `json.dumps(v, ensure_ascii=False, separators=(",", ":"))`: the call trace.
pub const COMPACT: Style = Style { indent: None, item_sep: ",", key_sep: ":", ensure_ascii: false };
/// `json.dumps(v, indent=1, ensure_ascii=False)`: transcript.json, meta.json, config.json.
pub const FILE: Style = Style { indent: Some(1), item_sep: ",", key_sep: ": ", ensure_ascii: false };
/// `json.dumps(v, indent=1)`: files Python writes with the default ensure_ascii (auth.json, session.json).
pub const FILE_ASCII: Style = Style { indent: Some(1), item_sep: ",", key_sep: ": ", ensure_ascii: true };

const HEX: &[u8; 16] = b"0123456789abcdef";
const SPACES: &str = "                                ";

const fn build_escape_table(ensure_ascii: bool) -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut b = 0usize;
    while b < 256 {
        t[b] = if b == b'"' as usize {
            1
        } else if b == b'\\' as usize {
            2
        } else if b == b'\n' as usize {
            3
        } else if b == b'\r' as usize {
            4
        } else if b == b'\t' as usize {
            5
        } else if b == 0x08 {
            6
        } else if b == 0x0c {
            7
        } else if b < 0x20 {
            8
        } else if ensure_ascii && b >= 0x7f {
            9
        } else {
            0
        };
        b += 1;
    }
    t
}

const ESCAPE_ASCII: [u8; 256] = build_escape_table(true);
const ESCAPE_UNICODE: [u8; 256] = build_escape_table(false);

trait Sink {
    fn push_str(&mut self, s: &str);
    fn push_byte(&mut self, b: u8);
}

impl Sink for String {
    #[inline]
    fn push_str(&mut self, s: &str) {
        String::push_str(self, s);
    }
    #[inline]
    fn push_byte(&mut self, b: u8) {
        self.push(b as char);
    }
}

struct HashSink {
    hasher: Sha256,
    len: usize,
    buf: Vec<u8>,
}

impl HashSink {
    fn new() -> Self {
        Self { hasher: Sha256::new(), len: 0, buf: Vec::with_capacity(8192) }
    }
    fn flush(&mut self) {
        if !self.buf.is_empty() {
            self.hasher.update(&self.buf);
            self.buf.clear();
        }
    }
    fn finish(mut self) -> (String, usize) {
        self.flush();
        (crate::util::digest_hex(&self.hasher.finalize()), self.len)
    }
}

impl Sink for HashSink {
    #[inline]
    fn push_str(&mut self, s: &str) {
        let b = s.as_bytes();
        self.len += b.len();
        if self.buf.len() + b.len() > self.buf.capacity() {
            self.flush();
            if b.len() >= self.buf.capacity() {
                self.hasher.update(b);
                return;
            }
        }
        self.buf.extend_from_slice(b);
    }
    #[inline]
    fn push_byte(&mut self, b: u8) {
        self.len += 1;
        if self.buf.len() == self.buf.capacity() {
            self.flush();
        }
        self.buf.push(b);
    }
}

struct CharCountSink(usize);

impl Sink for CharCountSink {
    #[inline]
    fn push_str(&mut self, s: &str) {
        self.0 += if s.is_ascii() { s.len() } else { s.chars().count() };
    }
    #[inline]
    fn push_byte(&mut self, _b: u8) {
        self.0 += 1;
    }
}

/// Exact Unicode scalar count of `to_string(v, style)` without allocating the serialized text.
pub(crate) fn char_len(v: &Value, style: Style) -> usize {
    let mut sink = CharCountSink(0);
    write_value_sink(&mut sink, v, style, 0);
    sink.0
}

pub fn dumps(v: &Value) -> String {
    to_string(v, DEFAULT)
}

pub fn to_string(v: &Value, style: Style) -> String {
    let mut out = String::with_capacity(shallow_capacity(v));
    write_value_sink(&mut out, v, style, 0);
    out
}

pub(crate) fn push_to(out: &mut String, v: &Value, style: Style) {
    write_value_sink(out, v, style, 0);
}

pub fn to_string_with_newline(v: &Value, style: Style) -> String {
    let mut out = String::with_capacity(shallow_capacity(v) + 1);
    write_value_sink(&mut out, v, style, 0);
    out.push('\n');
    out
}

pub fn dumps_object(m: &Map<String, Value>) -> String {
    to_string_object(m, DEFAULT)
}

pub fn to_string_object(m: &Map<String, Value>, style: Style) -> String {
    let mut out = String::with_capacity(shallow_map_capacity(m));
    write_object_sink(&mut out, m, style, 0);
    out
}

pub fn to_string_object_with_newline(m: &Map<String, Value>, style: Style) -> String {
    let mut out = String::with_capacity(shallow_map_capacity(m) + 1);
    write_object_sink(&mut out, m, style, 0);
    out.push('\n');
    out
}

pub(crate) fn to_string_items_file(items: &[Value]) -> String {
    let mut out = String::with_capacity(32 + items.len().saturating_mul(256));
    out.push_str("{\n \"items\": ");
    write_array_sink(&mut out, items, FILE, 1);
    out.push_str("\n}\n");
    out
}

pub(crate) fn to_string_sorted(v: &Value, style: Style) -> String {
    let mut out = String::with_capacity(shallow_capacity(v));
    write_sorted_sink(&mut out, v, style);
    out
}

pub(crate) fn hash_value(v: &Value, style: Style) -> (String, usize) {
    let mut sink = HashSink::new();
    write_value_sink(&mut sink, v, style, 0);
    sink.finish()
}

/// Stream a single JSON value directly into an existing `Sha256` hasher, returning bytes written.
pub(crate) fn update_hash_value(hasher: &mut Sha256, v: &Value, style: Style) -> usize {
    struct BorrowedHashSink<'a> {
        hasher: &'a mut Sha256,
        len: usize,
        buf: [u8; 4096],
        pos: usize,
    }
    impl BorrowedHashSink<'_> {
        #[inline]
        fn flush(&mut self) {
            if self.pos > 0 {
                self.hasher.update(&self.buf[..self.pos]);
                self.pos = 0;
            }
        }
    }
    impl Sink for BorrowedHashSink<'_> {
        #[inline]
        fn push_str(&mut self, s: &str) {
            let b = s.as_bytes();
            self.len += b.len();
            if self.pos + b.len() > self.buf.len() {
                self.flush();
                if b.len() >= self.buf.len() {
                    self.hasher.update(b);
                    return;
                }
            }
            self.buf[self.pos..self.pos + b.len()].copy_from_slice(b);
            self.pos += b.len();
        }
        #[inline]
        fn push_byte(&mut self, b: u8) {
            self.len += 1;
            if self.pos == self.buf.len() {
                self.flush();
            }
            self.buf[self.pos] = b;
            self.pos += 1;
        }
    }
    let mut sink = BorrowedHashSink { hasher, len: 0, buf: [0u8; 4096], pos: 0 };
    write_value_sink(&mut sink, v, style, 0);
    sink.flush();
    sink.len
}

pub(crate) fn hash_object(m: &Map<String, Value>, style: Style) -> (String, usize) {
    let mut sink = HashSink::new();
    write_object_sink(&mut sink, m, style, 0);
    sink.finish()
}

pub(crate) fn hash_object_with_hole(m: &Map<String, Value>, key: &str, hole: &str, style: Style) -> (String, usize) {
    let mut sink = HashSink::new();
    write_object_with_hole_sink(&mut sink, m, key, hole, style);
    sink.finish()
}

pub(crate) fn push_object_with_hole(out: &mut String, m: &Map<String, Value>, key: &str, hole: &str, style: Style) {
    write_object_with_hole_sink(out, m, key, hole, style);
}

pub(crate) fn hash_object_with_marked(
    m: &Map<String, Value>,
    key: &str,
    items: &[Value],
    points: &[usize],
    mark: impl Fn(&Value) -> Value,
    style: Style,
) -> (String, usize) {
    let mut sink = HashSink::new();
    let has_key = m.contains_key(key);
    if m.is_empty() && !has_key {
        sink.push_byte(b'{');
        write_str_sink(&mut sink, key, style.ensure_ascii);
        sink.push_str(style.key_sep);
        write_marked_array_sink(&mut sink, items, points, &mark, style);
        sink.push_byte(b'}');
        return sink.finish();
    }
    sink.push_byte(b'{');
    for (i, (k, x)) in m.iter().enumerate() {
        if i > 0 {
            sink.push_str(style.item_sep);
        }
        newline(&mut sink, style, 1);
        write_str_sink(&mut sink, k, style.ensure_ascii);
        sink.push_str(style.key_sep);
        if k == key {
            write_marked_array_sink(&mut sink, items, points, &mark, style);
        } else {
            write_value_sink(&mut sink, x, style, 1);
        }
    }
    if !has_key {
        if !m.is_empty() {
            sink.push_str(style.item_sep);
        }
        newline(&mut sink, style, 1);
        write_str_sink(&mut sink, key, style.ensure_ascii);
        sink.push_str(style.key_sep);
        write_marked_array_sink(&mut sink, items, points, &mark, style);
    }
    newline(&mut sink, style, 0);
    sink.push_byte(b'}');
    sink.finish()
}

/// SHA-256 of Python's `json.dumps(v, sort_keys=True, ...)` without cloning the value tree.
pub(crate) fn hash_sorted(v: &Value, style: Style) -> String {
    let mut sink = HashSink::new();
    write_sorted_sink(&mut sink, v, style);
    sink.finish().0
}

pub(crate) fn hash_sorted_slice(items: &[Value], style: Style) -> String {
    let mut sink = HashSink::new();
    write_sorted_array_sink(&mut sink, items, style);
    sink.finish().0
}

/// Computes `hash_sorted_slice(&items[..prefix], style)` and `hash_sorted_slice(items, style)` in a single pass.
pub(crate) fn hash_sorted_slice_prefix_and_full(items: &[Value], prefix: usize, style: Style) -> (String, String) {
    let prefix = prefix.min(items.len());
    let mut sink = HashSink::new();
    sink.push_byte(b'[');
    let mut prefix_hash = None;
    for (i, x) in items.iter().enumerate() {
        if i == prefix {
            sink.flush();
            let mut snap = sink.hasher.clone();
            snap.update(b"]");
            prefix_hash = Some(crate::util::digest_hex(&snap.finalize()));
        }
        if i > 0 {
            sink.push_str(style.item_sep);
        }
        write_sorted_sink(&mut sink, x, style);
    }
    sink.push_byte(b']');
    let full_hash = sink.finish().0;
    let prefix_hash = prefix_hash.unwrap_or_else(|| full_hash.clone());
    (prefix_hash, full_hash)
}

#[inline]
fn shallow_capacity(v: &Value) -> usize {
    match v {
        Value::Null => 4,
        Value::Bool(_) => 5,
        Value::Number(_) => 16,
        Value::String(s) => s.len() + 2,
        Value::Array(a) => 16 + a.len().saturating_mul(64),
        Value::Object(m) => shallow_map_capacity(m),
    }
}

#[inline]
fn shallow_map_capacity(m: &Map<String, Value>) -> usize {
    let mut cap = 16 + m.len().saturating_mul(32);
    for (k, v) in m {
        cap += k.len();
        match v {
            Value::String(s) => cap += s.len(),
            Value::Array(a) => cap += a.len().saturating_mul(128),
            Value::Object(o) => cap += o.len().saturating_mul(32),
            _ => {}
        }
    }
    cap
}

/// Split Python's default encoding around a top-level array so the trace verifier can stream
/// its items into the hash. Splitting on a text marker would also match nested keys and values.
pub(crate) fn array_frame(frame: &Map<String, Value>, key: &str) -> Option<(String, String)> {
    let mut text = String::with_capacity(256);
    text.push('{');
    let mut prefix = None;
    for (i, (name, v)) in frame.iter().enumerate() {
        if i != 0 {
            text.push_str(DEFAULT.item_sep);
        }
        write_str(&mut text, name, DEFAULT.ensure_ascii);
        text.push_str(DEFAULT.key_sep);
        if name == key {
            text.push('[');
            prefix = Some(std::mem::replace(&mut text, String::from("]")));
        } else {
            write_value_sink(&mut text, v, DEFAULT, 1);
        }
    }
    text.push('}');
    Some((prefix?, text))
}

#[inline]
fn newline<S: Sink>(out: &mut S, style: Style, level: usize) {
    if let Some(n) = style.indent {
        out.push_byte(b'\n');
        let mut rem = n * level;
        while rem > 0 {
            let chunk = rem.min(SPACES.len());
            out.push_str(&SPACES[..chunk]);
            rem -= chunk;
        }
    }
}

#[inline]
fn write_u64<S: Sink>(out: &mut S, mut n: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.push_str(std::str::from_utf8(&buf[i..]).unwrap());
}

#[inline]
fn write_i64<S: Sink>(out: &mut S, n: i64) {
    if n < 0 {
        out.push_byte(b'-');
        write_u64(out, n.unsigned_abs());
    } else {
        write_u64(out, n as u64);
    }
}

fn write_object_with_hole_sink<S: Sink>(out: &mut S, m: &Map<String, Value>, key: &str, hole: &str, style: Style) {
    if m.is_empty() {
        out.push_str("{}");
        return;
    }
    out.push_byte(b'{');
    for (i, (k, x)) in m.iter().enumerate() {
        if i > 0 {
            out.push_str(style.item_sep);
        }
        newline(out, style, 1);
        write_str_sink(out, k, style.ensure_ascii);
        out.push_str(style.key_sep);
        if k == key {
            write_str_sink(out, hole, style.ensure_ascii);
        } else {
            write_value_sink(out, x, style, 1);
        }
    }
    newline(out, style, 0);
    out.push_byte(b'}');
}

fn write_marked_array_sink<S: Sink>(
    out: &mut S,
    items: &[Value],
    points: &[usize],
    mark: &impl Fn(&Value) -> Value,
    style: Style,
) {
    if items.is_empty() {
        out.push_str("[]");
        return;
    }
    out.push_byte(b'[');
    for (i, x) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(style.item_sep);
        }
        newline(out, style, 2);
        if points.contains(&i) {
            let marked = mark(x);
            write_value_sink(out, &marked, style, 2);
        } else {
            write_value_sink(out, x, style, 2);
        }
    }
    newline(out, style, 1);
    out.push_byte(b']');
}

fn write_object_sink<S: Sink>(out: &mut S, m: &Map<String, Value>, style: Style, level: usize) {
    if m.is_empty() {
        out.push_str("{}");
        return;
    }
    out.push_byte(b'{');
    for (i, (k, x)) in m.iter().enumerate() {
        if i > 0 {
            out.push_str(style.item_sep);
        }
        newline(out, style, level + 1);
        write_str_sink(out, k, style.ensure_ascii);
        out.push_str(style.key_sep);
        write_value_sink(out, x, style, level + 1);
    }
    newline(out, style, level);
    out.push_byte(b'}');
}

fn write_array_sink<S: Sink>(out: &mut S, a: &[Value], style: Style, level: usize) {
    if a.is_empty() {
        out.push_str("[]");
        return;
    }
    out.push_byte(b'[');
    for (i, x) in a.iter().enumerate() {
        if i > 0 {
            out.push_str(style.item_sep);
        }
        newline(out, style, level + 1);
        write_value_sink(out, x, style, level + 1);
    }
    newline(out, style, level);
    out.push_byte(b']');
}

fn write_value_sink<S: Sink>(out: &mut S, v: &Value, style: Style, level: usize) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                write_i64(out, i);
            } else if let Some(u) = n.as_u64() {
                write_u64(out, u);
            } else {
                write_float_sink(out, n.as_f64().unwrap_or(0.0));
            }
        }
        Value::String(s) => write_str_sink(out, s, style.ensure_ascii),
        Value::Array(a) => write_array_sink(out, a, style, level),
        Value::Object(m) => write_object_sink(out, m, style, level),
    }
}

fn write_sorted_array_sink<S: Sink>(out: &mut S, a: &[Value], style: Style) {
    if a.is_empty() {
        out.push_str("[]");
        return;
    }
    out.push_byte(b'[');
    for (i, x) in a.iter().enumerate() {
        if i > 0 {
            out.push_str(style.item_sep);
        }
        write_sorted_sink(out, x, style);
    }
    out.push_byte(b']');
}

fn write_sorted_sink<S: Sink>(out: &mut S, v: &Value, style: Style) {
    match v {
        Value::Array(a) => write_sorted_array_sink(out, a, style),
        Value::Object(m) => {
            if m.is_empty() {
                out.push_str("{}");
                return;
            }
            if m.len() == 1 {
                let (k, x) = m.iter().next().unwrap();
                out.push_byte(b'{');
                write_str_sink(out, k, style.ensure_ascii);
                out.push_str(style.key_sep);
                write_sorted_sink(out, x, style);
                out.push_byte(b'}');
                return;
            }
            out.push_byte(b'{');
            if m.len() <= 16 {
                let mut stack = [("", &Value::Null); 16];
                for (slot, (k, x)) in stack.iter_mut().zip(m.iter()) {
                    *slot = (k.as_str(), x);
                }
                let entries = &mut stack[..m.len()];
                entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
                for (i, (k, x)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push_str(style.item_sep);
                    }
                    write_str_sink(out, k, style.ensure_ascii);
                    out.push_str(style.key_sep);
                    write_sorted_sink(out, x, style);
                }
            } else {
                let mut entries: Vec<(&str, &Value)> = m.iter().map(|(k, x)| (k.as_str(), x)).collect();
                entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
                for (i, (k, x)) in entries.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str(style.item_sep);
                    }
                    write_str_sink(out, k, style.ensure_ascii);
                    out.push_str(style.key_sep);
                    write_sorted_sink(out, x, style);
                }
            }
            out.push_byte(b'}');
        }
        other => write_value_sink(out, other, style, 0),
    }
}

#[inline]
fn push_u16_escape<S: Sink>(out: &mut S, u: u16) {
    let esc = [
        b'\\',
        b'u',
        HEX[((u >> 12) & 0xf) as usize],
        HEX[((u >> 8) & 0xf) as usize],
        HEX[((u >> 4) & 0xf) as usize],
        HEX[(u & 0xf) as usize],
    ];
    out.push_str(std::str::from_utf8(&esc).unwrap());
}

#[inline]
fn has_escape_word(word: u64, ensure_ascii: bool) -> bool {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    // Fast-path clean 7-bit ASCII chunks; any non-ASCII byte falls back to the scalar table.
    if (word & HI) != 0 {
        return true;
    }
    // Since every byte has bit 7 == 0, `word - 0x20*LO` sets bit 7 iff some byte < 0x20.
    if (word.wrapping_sub(0x20 * LO) & HI) != 0 {
        return true;
    }
    // When ensure_ascii, 0x7f also needs escaping: `word + 0x01*LO` sets bit 7 iff some byte == 0x7f.
    if ensure_ascii && (word.wrapping_add(LO) & HI) != 0 {
        return true;
    }
    let q = word ^ (0x22 * LO);
    if (q.wrapping_sub(LO) & !q & HI) != 0 {
        return true;
    }
    let bs = word ^ (0x5c * LO);
    (bs.wrapping_sub(LO) & !bs & HI) != 0
}

fn write_str_sink<S: Sink>(out: &mut S, s: &str, ensure_ascii: bool) {
    out.push_byte(b'"');
    let table = if ensure_ascii { &ESCAPE_ASCII } else { &ESCAPE_UNICODE };
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        while i + 8 <= bytes.len() {
            let word = u64::from_ne_bytes(bytes[i..i + 8].try_into().unwrap());
            if has_escape_word(word, ensure_ascii) {
                break;
            }
            i += 8;
        }
        if i >= bytes.len() {
            break;
        }
        let code = table[bytes[i] as usize];
        if code == 0 {
            i += 1;
            continue;
        }
        if start < i {
            out.push_str(&s[start..i]);
        }
        match code {
            1 => {
                out.push_str("\\\"");
                i += 1;
            }
            2 => {
                out.push_str("\\\\");
                i += 1;
            }
            3 => {
                out.push_str("\\n");
                i += 1;
            }
            4 => {
                out.push_str("\\r");
                i += 1;
            }
            5 => {
                out.push_str("\\t");
                i += 1;
            }
            6 => {
                out.push_str("\\b");
                i += 1;
            }
            7 => {
                out.push_str("\\f");
                i += 1;
            }
            8 => {
                push_u16_escape(out, bytes[i] as u16);
                i += 1;
            }
            _ => {
                let c = s[i..].chars().next().unwrap();
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    push_u16_escape(out, *unit);
                }
                i += c.len_utf8();
            }
        }
        start = i;
    }
    if start < bytes.len() {
        out.push_str(&s[start..]);
    }
    out.push_byte(b'"');
}

/// A JSON string as CPython writes it: `ESCAPE` (ensure_ascii=False) or `ESCAPE_ASCII` (everything outside space..~).
pub fn write_str(out: &mut String, s: &str, ensure_ascii: bool) {
    write_str_sink(out, s, ensure_ascii);
}

struct StackFloatBuf {
    buf: [u8; 40],
    len: usize,
}

impl std::fmt::Write for StackFloatBuf {
    #[inline]
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let b = s.as_bytes();
        let n = b.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
        self.len += n;
        Ok(())
    }
}

fn write_float_sink<S: Sink>(out: &mut S, f: f64) {
    if f.is_nan() {
        out.push_str("NaN");
        return;
    }
    if f.is_infinite() {
        out.push_str(if f > 0.0 { "Infinity" } else { "-Infinity" });
        return;
    }
    // At decimal ties Python and serde_json pick the even final digit. Rust's LowerExp can
    // pick the larger digit instead. Keep serde_json's digits and normalize the exponent.
    let num = serde_json::Number::from_f64(f).unwrap();
    let mut sb = StackFloatBuf { buf: [0u8; 40], len: 0 };
    use std::fmt::Write as _;
    let _ = write!(sb, "{num}");
    let text = std::str::from_utf8(&sb.buf[..sb.len]).unwrap();
    if let Some((mantissa, exponent)) = text.split_once('e') {
        let exp = exponent.parse::<i32>().unwrap();
        out.push_str(mantissa);
        out.push_byte(b'e');
        out.push_byte(if exp < 0 { b'-' } else { b'+' });
        let abs = exp.unsigned_abs();
        if abs < 10 {
            out.push_byte(b'0');
        }
        write_u64(out, abs as u64);
        return;
    }
    // serde_json uses fixed notation for 1e-5 through 9.99…e-5. Python switches one place earlier.
    if let Some(digits) = text.trim_start_matches('-').strip_prefix("0.0000") {
        let (first, rest) = digits.split_at(1);
        if f < 0.0 {
            out.push_byte(b'-');
        }
        out.push_str(first);
        if !rest.is_empty() {
            out.push_byte(b'.');
            out.push_str(rest);
        }
        out.push_str("e-05");
        return;
    }
    out.push_str(text);
}

/// `repr(float)`: the shortest digits that read back as the same float, in fixed notation from 1e-4 up to 1e16 and in
/// exponent notation (`1e-05`, `1.5e+16`) outside it.
pub fn float_repr(f: f64) -> String {
    let mut out = String::with_capacity(24);
    write_float_sink(&mut out, f);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn floats_match_python_repr() {
        let cases = [
            (0.1, "0.1"),
            (1.0, "1.0"),
            (100.0, "100.0"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (-9.640814826405997e-05, "-9.640814826405997e-05"),
            (35035227098060.812, "35035227098060.812"),
            (-1913770514599946.2, "-1913770514599946.2"),
            (1.5e-7, "1.5e-07"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (123456789012345.6, "123456789012345.6"),
            (-2.5, "-2.5"),
            (0.0, "0.0"),
            #[allow(clippy::approx_constant)] // the literal itself is the test: repr(3.14159)
            (3.14159, "3.14159"),
            (1e22, "1e+22"),
        ];
        for (f, want) in cases {
            assert_eq!(float_repr(f), want, "repr({f})");
        }
    }

    #[test]
    fn default_separators_and_ascii_escapes() {
        let v = json!({"a": [1, 2.5, "é"], "b": {}, "c": [], "d": null, "e": "x\"\\\n\u{1}"});
        assert_eq!(dumps(&v), r#"{"a": [1, 2.5, "\u00e9"], "b": {}, "c": [], "d": null, "e": "x\"\\\n\u0001"}"#);
    }

    #[test]
    fn astral_characters_become_surrogate_pairs() {
        assert_eq!(dumps(&json!("😀")), r#""\ud83d\ude00""#);
        assert_eq!(to_string(&json!("😀"), UNICODE), "\"😀\"");
        // DEL is escaped only with ensure_ascii
        assert_eq!(dumps(&json!("\u{7f}")), r#""\u007f""#);
        assert_eq!(to_string(&json!("\u{7f}"), UNICODE), "\"\u{7f}\"");
    }

    #[test]
    fn indent_one_matches_python_files() {
        let v = json!({"items": [{"role": "user", "content": []}], "n": 1});
        let want = "{\n \"items\": [\n  {\n   \"role\": \"user\",\n   \"content\": []\n  }\n ],\n \"n\": 1\n}";
        assert_eq!(to_string(&v, FILE), want);
    }

    #[test]
    fn compact_style() {
        assert_eq!(to_string(&json!({"h": "x", "v": [1, {"a": true}]}), COMPACT), r#"{"h":"x","v":[1,{"a":true}]}"#);
    }

    #[test]
    fn streaming_hash_matches_materialized_string() {
        let v = json!({"z": "hello\n世界😀\"\\", "a": [1, -42, 0.00001, {"b": true, "a": null}]});
        for style in [DEFAULT, UNICODE, COMPACT, FILE, FILE_ASCII] {
            let s = to_string(&v, style);
            assert_eq!(hash_value(&v, style), (crate::util::sha_hex(s.as_bytes()), s.len()));
        }
        let sorted = json!({"a": [1, -42, 0.00001, {"a": null, "b": true}], "z": "hello\n世界😀\"\\"});
        assert_eq!(hash_sorted(&v, DEFAULT), crate::util::sha_hex(dumps(&sorted).as_bytes()));
        assert_eq!(to_string_sorted(&v, UNICODE), to_string(&sorted, UNICODE));
        let items = vec![json!({"role": "user", "content": "hi"})];
        assert_eq!(to_string_items_file(&items), to_string_with_newline(&json!({"items": items}), FILE));
    }

    #[test]
    fn prefix_and_override_streaming_hashes_match_materialized() {
        let items = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "one"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "two"}]}),
            json!({"role": "user", "content": [{"type": "text", "text": "three"}]}),
        ];
        for prefix in 0..=items.len() {
            let (p, f) = hash_sorted_slice_prefix_and_full(&items, prefix, UNICODE);
            assert_eq!(p, hash_sorted_slice(&items[..prefix], UNICODE), "prefix={prefix}");
            assert_eq!(f, hash_sorted_slice(&items, UNICODE), "full prefix={prefix}");
        }
        let body = json!({"model": "m", "messages": items, "max_tokens": 100});
        let m = body.as_object().unwrap();
        let mut with_hole = m.clone();
        with_hole.insert("messages".into(), json!("<items>"));
        assert_eq!(hash_object_with_hole(m, "messages", "<items>", COMPACT), hash_object(&with_hole, COMPACT));
        let mut hole_str = String::new();
        push_object_with_hole(&mut hole_str, m, "messages", "<items>", COMPACT);
        assert_eq!(hole_str, to_string_object(&with_hole, COMPACT));
        let mark_fn = |it: &Value| {
            let mut c = it.clone();
            if let Some(a) = c.get_mut("content").and_then(Value::as_array_mut) {
                if let Some(last) = a.last_mut().and_then(Value::as_object_mut) {
                    last.insert("cache_control".into(), json!({"type": "ephemeral"}));
                }
            }
            c
        };
        let mut manual = m.clone();
        manual.insert(
            "messages".into(),
            Value::Array(items.iter().enumerate().map(|(i, x)| if i == 1 { mark_fn(x) } else { x.clone() }).collect()),
        );
        assert_eq!(
            hash_object_with_marked(m, "messages", &items, &[1], mark_fn, DEFAULT),
            hash_object(&manual, DEFAULT)
        );
    }

    #[test]
    fn swar_string_escape_matches_every_char_and_alignment() {
        let mut special: Vec<char> = (0u8..=0x7fu8).map(char::from).collect();
        special.extend(['é', '界', '😀']);
        for lead in 0..9 {
            let prefix = "a".repeat(lead);
            for &ch in &special {
                let s = format!("{prefix}{ch}bbbbbbbb");
                let v = Value::String(s.clone());
                for style in [DEFAULT, UNICODE] {
                    let got = to_string(&v, style);
                    let mut ref_out = String::from("\"");
                    for c in s.chars() {
                        match c {
                            '"' => ref_out.push_str("\\\""),
                            '\\' => ref_out.push_str("\\\\"),
                            '\x08' => ref_out.push_str("\\b"),
                            '\x0c' => ref_out.push_str("\\f"),
                            '\n' => ref_out.push_str("\\n"),
                            '\r' => ref_out.push_str("\\r"),
                            '\t' => ref_out.push_str("\\t"),
                            c if (c as u32) < 0x20 => ref_out.push_str(&format!("\\u{:04x}", c as u32)),
                            c if style.ensure_ascii && (c as u32) >= 0x7f => {
                                let mut buf = [0u16; 2];
                                for u in c.encode_utf16(&mut buf) {
                                    ref_out.push_str(&format!("\\u{u:04x}"));
                                }
                            }
                            c => ref_out.push(c),
                        }
                    }
                    ref_out.push('"');
                    assert_eq!(got, ref_out, "lead={lead} ch={ch:?} ascii={}", style.ensure_ascii);
                }
            }
        }
        let sample = json!({"k": "abcdefgh\"12345678\\世界", "n": [1, 2.5, -0.0, true, null]});
        let mut hasher = Sha256::new();
        update_hash_value(&mut hasher, &sample, DEFAULT);
        let direct = crate::util::digest_hex(&hasher.finalize());
        assert_eq!(direct, crate::util::sha_hex(dumps(&sample).as_bytes()));
    }
}
