//! The strict reader every body goes through (PROTOCOL.md section 7.2).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::RangeInclusive;

/// The largest body: 8 KiB (PROTOCOL.md section 7.2).
pub const MAX_BODY_BYTES: usize = 8192;

/// Every integer a body can carry, for a key whose rule is checked after reading.
pub const ANY_INT: RangeInclusive<i64> = i64::MIN..=i64::MAX;

/// Why a body was refused: not one UTF-8 JSON object of at most 8 KiB, a key missing, of the
/// wrong type or outside its rule, or a duplicate key at any depth. Unknown keys are not an error.
/// An encoder returns it too for a value no reader would accept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Malformed(pub String);

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "wire: malformed body: {}", self.0)
    }
}

pub(crate) fn malformed(reason: impl Into<String>) -> Malformed {
    Malformed(reason.into())
}

/// `Ok` when a value keeps its rule; otherwise it is malformed, and `rule` says why.
pub(crate) fn check(ok: bool, rule: &str) -> Result<(), Malformed> {
    if ok { Ok(()) } else { Err(malformed(rule)) }
}

/// A top-level value; what nests below a key is checked and dropped.
#[derive(Debug)]
enum Value {
    Str(String),
    /// A number's text, as the body spells it.
    Num(String),
    Bool(bool),
    /// `null`, an object or an array.
    Other,
}

/// A body read by [`read_strict`]: its top-level keys, read through typed accessors. A key that is
/// absent and a key that is `null` stay apart.
#[derive(Debug)]
pub struct StrictObject {
    fields: HashMap<String, Value>,
}

/// Reads a body under PROTOCOL.md section 7.2: at most 8 KiB of UTF-8 holding one JSON object
/// and whitespace. Every key is compared after unescaping, at every depth, so `"m\u0065m"`
/// repeats `"mem"`; a string with an unpaired surrogate escape is refused anywhere. Nesting is
/// walked with a stack on the heap, so any depth that fits in 8 KiB is read.
pub fn read_strict(bytes: &[u8]) -> Result<StrictObject, Malformed> {
    if bytes.len() > MAX_BODY_BYTES {
        return Err(malformed(format!("body is {} bytes", bytes.len())));
    }
    if std::str::from_utf8(bytes).is_err() {
        return Err(malformed("body is not valid UTF-8"));
    }
    let mut p = Cursor { b: bytes, i: 0 };
    p.ws();
    if !p.eat(b'{') {
        return Err(malformed("body is not a JSON object"));
    }
    let mut fields = HashMap::new();
    // An object's frame holds the keys seen so far, unescaped; an array's is `None`.
    let mut stack: Vec<Option<HashSet<String>>> = vec![Some(HashSet::new())];
    let mut state = State::Open;
    while let Some(frame) = stack.last_mut() {
        p.ws();
        let closer = frame.as_ref().map_or(b']', |_| b'}');
        if state == State::After || (state == State::Open && p.peek() == Some(closer)) {
            if state == State::After && p.eat(b',') {
                state = State::Next;
            } else {
                p.expect(closer)?;
                stack.pop();
                state = State::After;
            }
            continue;
        }
        let key = match frame {
            Some(keys) => {
                let key = p.string()?;
                if !keys.insert(key.clone()) {
                    return Err(malformed(format!("duplicate key {key:?}")));
                }
                p.ws();
                p.expect(b':')?;
                p.ws();
                Some(key)
            }
            None => None,
        };
        let top = stack.len() == 1;
        let value = match p.peek() {
            Some(open @ (b'{' | b'[')) => {
                p.i += 1;
                stack.push((open == b'{').then(HashSet::new));
                state = State::Open;
                Value::Other
            }
            _ => {
                state = State::After;
                p.scalar()?
            }
        };
        if let (true, Some(key)) = (top, key) {
            fields.insert(key, value);
        }
    }
    p.ws();
    if p.i != bytes.len() {
        return Err(malformed("data after the object"));
    }
    Ok(StrictObject { fields })
}

/// Where the reader stands inside the innermost object or array.
#[derive(Clone, Copy, PartialEq)]
enum State {
    /// Just after `{` or `[`: a member or the closer.
    Open,
    /// After a comma: a member.
    Next,
    /// After a member: a comma or the closer.
    After,
}

fn invalid() -> Malformed {
    malformed("body is not valid JSON")
}

struct Cursor<'a> {
    b: &'a [u8],
    i: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn bump(&mut self) -> Result<u8, Malformed> {
        let c = self.peek().ok_or_else(invalid)?;
        self.i += 1;
        Ok(c)
    }

    fn eat(&mut self, c: u8) -> bool {
        let found = self.peek() == Some(c);
        self.i += usize::from(found);
        found
    }

    fn expect(&mut self, c: u8) -> Result<(), Malformed> {
        if self.eat(c) { Ok(()) } else { Err(invalid()) }
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.i;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        self.i - start
    }

    fn scalar(&mut self) -> Result<Value, Malformed> {
        let literal = |p: &mut Self, word: &[u8], v: Value| {
            if p.b.get(p.i..p.i + word.len()) != Some(word) {
                return Err(invalid());
            }
            p.i += word.len();
            Ok(v)
        };
        match self.peek() {
            Some(b'"') => Ok(Value::Str(self.string()?)),
            Some(b't') => literal(self, b"true", Value::Bool(true)),
            Some(b'f') => literal(self, b"false", Value::Bool(false)),
            Some(b'n') => literal(self, b"null", Value::Other),
            _ => self.number(),
        }
    }

    /// A number as RFC 8259 spells it; its text is kept for the reader of its key.
    fn number(&mut self) -> Result<Value, Malformed> {
        let start = self.i;
        self.eat(b'-');
        if !self.eat(b'0') && self.digits() == 0 {
            return Err(invalid());
        }
        if self.eat(b'.') && self.digits() == 0 {
            return Err(invalid());
        }
        if self.eat(b'e') || self.eat(b'E') {
            let _sign = self.eat(b'+') || self.eat(b'-');
            if self.digits() == 0 {
                return Err(invalid());
            }
        }
        let text = self.b.get(start..self.i).ok_or_else(invalid)?;
        Ok(Value::Num(String::from_utf8_lossy(text).into_owned()))
    }

    fn string(&mut self) -> Result<String, Malformed> {
        self.expect(b'"')?;
        let mut out = Vec::new();
        loop {
            let c = match self.bump()? {
                b'"' => break,
                b'\\' => match self.bump()? {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\u{8}',
                    b'f' => '\u{c}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => self.unicode()?,
                    _ => return Err(invalid()),
                },
                c if c < 0x20 => return Err(invalid()),
                c => {
                    out.push(c);
                    continue;
                }
            };
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
        String::from_utf8(out).map_err(|_| malformed("body is not valid UTF-8"))
    }

    fn hex4(&mut self) -> Result<u32, Malformed> {
        let digits = self.b.get(self.i..self.i + 4).ok_or_else(invalid)?;
        if !digits.iter().all(u8::is_ascii_hexdigit) {
            return Err(invalid());
        }
        self.i += 4;
        let text = std::str::from_utf8(digits).map_err(|_| invalid())?;
        u32::from_str_radix(text, 16).map_err(|_| invalid())
    }

    /// The character of a `\u` escape: a high surrogate must be followed at once by a `\u`
    /// escape of a low one, and a low one must follow a high one.
    fn unicode(&mut self) -> Result<char, Malformed> {
        let hi = self.hex4()?;
        let code = match hi {
            0xd800..=0xdbff => {
                let paired = self.eat(b'\\') && self.eat(b'u');
                let lo = if paired { self.hex4()? } else { 0 };
                if !(0xdc00..=0xdfff).contains(&lo) {
                    return Err(malformed("unpaired high surrogate escape"));
                }
                0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00)
            }
            0xdc00..=0xdfff => return Err(malformed("unpaired low surrogate escape")),
            _ => hi,
        };
        char::from_u32(code).ok_or_else(invalid)
    }
}

impl StrictObject {
    pub fn has(&self, key: &str) -> bool {
        self.fields.contains_key(key)
    }

    fn get(&self, key: &str) -> Result<&Value, Malformed> {
        self.fields
            .get(key)
            .ok_or_else(|| malformed(format!("key {key:?} is missing")))
    }

    pub fn str(&self, key: &str) -> Result<&str, Malformed> {
        match self.get(key)? {
            Value::Str(s) => Ok(s),
            _ => Err(malformed(format!("{key:?} is not a string"))),
        }
    }

    pub fn boolean(&self, key: &str) -> Result<bool, Malformed> {
        match self.get(key)? {
            Value::Bool(b) => Ok(*b),
            _ => Err(malformed(format!("{key:?} is not a boolean"))),
        }
    }

    /// An integer (PROTOCOL.md section 1: no fraction, no exponent, within the signed 64-bit
    /// range) inside `range`.
    pub fn int(&self, key: &str, range: RangeInclusive<i64>) -> Result<i64, Malformed> {
        let n = match self.get(key)? {
            Value::Num(t) if t.bytes().all(|c| c.is_ascii_digit() || c == b'-') => t.parse().ok(),
            _ => None,
        };
        n.filter(|n| range.contains(n)).ok_or_else(|| {
            let (lo, hi) = range.into_inner();
            malformed(format!("{key:?} is not an integer in [{lo}, {hi}]"))
        })
    }

    /// A finite number.
    pub fn float(&self, key: &str) -> Result<f64, Malformed> {
        let f = match self.get(key)? {
            Value::Num(t) => t.parse::<f64>().ok().filter(|f| f.is_finite()),
            _ => None,
        };
        f.ok_or_else(|| malformed(format!("{key:?} is not a number")))
    }

    /// An optional key read with `read`: `None` when it is absent; present, it must read.
    pub fn optional<T>(
        &self,
        key: &str,
        read: impl FnOnce(&Self, &str) -> Result<T, Malformed>,
    ) -> Result<Option<T>, Malformed> {
        if self.has(key) {
            read(self, key).map(Some)
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    // One body per line. A duplicate spelled with an escape is among them. Mutation: compare keys
    // before unescaping; that row is then accepted and this goes red.
    const REFUSED: &str = r#"{"label":"x","label":"y"}
{"need_mib":128,"need\u005fmib":256}
{"extra":{"a":{"b":1,"b":2}}}
{"extra":[{"b":1,"b":2}]}
{"label":"\ud800"}
{"label":"\udc00"}
{"label":"\ude00\ud83d"}
{"label":"\ud83d\u0041"}
{"label":"\ud83dx"}
{"label":"x","\ud800":1}
{"e":[{"k":"\udfff"}]}
{"label":"\ud83d\ude00\ud83d"}
[]
"x"
null
{"a":1} x
{"a":1}{"a":1}
{"a":1} {}
{"a":1
{"a":1,}
{"a":[1,]}
{"a":01}
{"a":-}
{"a":1.}
{"a":.5}
{"a":+1}
{"a":tru}
{"a":"\x"}
{"a":"\u12"}
{'a':1}
{"a" 1}
{"a":1 "b":2}
{"a":}
{"a":[{"b":1}}
{1:1}"#;

    const ACCEPTED: &str = r#"{}
{"future":{"a":[1,{"b":null}],"c":1.5},"need":{"mem":[1,2]},"t":true,"f":false}
{"big":1e999,"long":123456789012345678901234567890,"neg":-0.5E-3}
{"a":"\\ud800","b":"\uD83D\uDE00","c":"\ud83d\ude00\\ud800"}
{"a":{"b":1},"b":{"b":1},"c":[{"b":1},{"b":1}]}
{"esc":"\"\\\/\b\f\n\r\t\u0000"}"#;

    #[test]
    fn refuses_what_section_7_2_refuses() {
        let big = format!(r#"{{"pad":"{}"}}"#, "a".repeat(MAX_BODY_BYTES - 9));
        let odd: [&[u8]; 6] = [
            b"",
            b" ",
            b"{\"a\":\"\xff\"}",
            b"\xef\xbb\xbf{}",
            b"{\"a\":\"\n\"}",
            big.as_bytes(),
        ];
        for body in REFUSED.lines().map(str::as_bytes).chain(odd) {
            assert!(
                read_strict(body).is_err(),
                "accepted {:?}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn accepts_what_section_7_2_accepts() {
        let full = format!(r#"{{"pad":"{}"}}"#, "a".repeat(MAX_BODY_BYTES - 10));
        for body in ACCEPTED.lines().chain([" {\"a\":1}\n\t ", &full]) {
            assert!(read_strict(body.as_bytes()).is_ok(), "refused {body}");
        }
    }

    // Nesting depth alone never refuses a body. Mutation: refuse past 128 levels, as a recursive
    // reader with a depth guard does; this goes red.
    #[test]
    fn any_depth_that_fits() {
        let deep = |open: &str, close: &str, n| {
            format!("{{\"a\":{}1{}}}", open.repeat(n), close.repeat(n))
        };
        for body in [deep("[", "]", 4090), deep("{\"a\":", "}", 1350)] {
            assert!(body.len() <= MAX_BODY_BYTES);
            assert!(read_strict(body.as_bytes()).is_ok());
        }
    }

    const TYPED: &[u8] =
        br#"{"s":"A\u0041\n\\\ud83d\ude00","t":true,"n":null,"i":-0,"max":9223372036854775807,
        "over":9223372036854775808,"frac":1.0,"exp":1e3,"share":0.04,"huge":1e999,"obj":{}}"#;

    #[test]
    fn typed_fields() {
        let o = read_strict(TYPED).unwrap();
        assert_eq!(o.str("s"), Ok("AA\n\\\u{1f600}"));
        assert_eq!(o.boolean("t"), Ok(true));
        assert_eq!(o.int("i", ANY_INT), Ok(0));
        assert_eq!(o.int("max", 0..=i64::MAX), Ok(i64::MAX));
        assert_eq!(o.float("share"), Ok(0.04));
        assert!(o.has("n") && !o.has("absent"));
        assert_eq!(o.optional("absent", StrictObject::boolean), Ok(None));
        assert_eq!(o.optional("t", StrictObject::boolean), Ok(Some(true)));
        for key in ["over", "frac", "exp", "s", "n", "obj", "absent"] {
            assert!(o.int(key, ANY_INT).is_err(), "{key} read as an integer");
        }
        assert!(o.int("max", 0..=i64::MAX - 1).is_err() && o.int("i", 1..=5).is_err());
        assert!(o.str("t").is_err() && o.boolean("n").is_err() && o.str("absent").is_err());
        assert!(o.float("huge").is_err() && o.float("s").is_err());
        assert!(o.optional("n", StrictObject::boolean).is_err());
    }
}
