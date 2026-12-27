//! Minimal JSON: a writer for `--json` and a scanner for the flat objects that
//! `termux-battery-status` / `termux-wifi-connectioninfo` print. No serde.

use std::fmt::Write;

/// Longest input `scan_flat` will look at.
const MAX_INPUT: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum JsonVal {
    Num(f64),
    Str(String),
    Null,
    Bool(bool),
}

/// Key/value pairs of one flat JSON object. Anything malformed ends the scan and the
/// pairs read so far are returned; a nested object or array ends it too. Strings are
/// returned as sent: callers must `clean()` them before display.
pub fn scan_flat(s: &str) -> Vec<(String, JsonVal)> {
    let mut end = s.len().min(MAX_INPUT);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut p = Scanner {
        b: &s.as_bytes()[..end],
        i: 0,
    };
    let mut out = Vec::new();
    p.object(&mut out);
    out
}

struct Scanner<'a> {
    b: &'a [u8],
    i: usize,
}

impl Scanner<'_> {
    fn ws(&mut self) {
        while self.b.get(self.i).is_some_and(u8::is_ascii_whitespace) {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        let hit = self.b.get(self.i) == Some(&c);
        self.i += usize::from(hit);
        hit
    }

    fn object(&mut self, out: &mut Vec<(String, JsonVal)>) -> Option<()> {
        if !self.eat(b'{') || self.eat(b'}') {
            return None;
        }
        loop {
            let key = self.string()?;
            if !self.eat(b':') {
                return None;
            }
            let val = self.value()?;
            out.push((key, val));
            if !self.eat(b',') {
                return None; // `}` or garbage: either way, done
            }
        }
    }

    fn value(&mut self) -> Option<JsonVal> {
        self.ws();
        let rest = self.b.get(self.i..)?;
        let literal = |this: &mut Self, word: &[u8], v: JsonVal| {
            rest.starts_with(word).then(|| {
                this.i += word.len();
                v
            })
        };
        match *rest.first()? {
            b'"' => self.string().map(JsonVal::Str),
            b'n' => literal(self, b"null", JsonVal::Null),
            b't' => literal(self, b"true", JsonVal::Bool(true)),
            b'f' => literal(self, b"false", JsonVal::Bool(false)),
            b'-' | b'0'..=b'9' => {
                let n = rest
                    .iter()
                    .take_while(|c| b"+-.eE0123456789".contains(c))
                    .count();
                let v: f64 = std::str::from_utf8(&rest[..n]).ok()?.parse().ok()?;
                self.i += n;
                v.is_finite().then_some(JsonVal::Num(v))
            }
            _ => None, // nested object/array or junk
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let h = self.b.get(self.i..self.i + 4)?;
        if !h.iter().all(u8::is_ascii_hexdigit) {
            return None; // from_str_radix would also accept a leading `+`
        }
        let v = u32::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()?;
        self.i += 4;
        Some(v)
    }

    fn string(&mut self) -> Option<String> {
        self.ws();
        if self.b.get(self.i) != Some(&b'"') {
            return None;
        }
        self.i += 1;
        let mut out = Vec::new();
        loop {
            let c = *self.b.get(self.i)?;
            self.i += 1;
            match c {
                b'"' => return Some(String::from_utf8_lossy(&out).into_owned()),
                b'\\' => {
                    let e = *self.b.get(self.i)?;
                    self.i += 1;
                    let ch = match e {
                        b'"' | b'\\' | b'/' => e as char,
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'u' => self.unicode_escape()?,
                        _ => return None,
                    };
                    let mut tmp = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                }
                _ => out.push(c),
            }
        }
    }

    /// After `\u`: one code unit, joined with a following `\uDC00..` low surrogate when the
    /// first is a high surrogate. Lone surrogates become U+FFFD.
    fn unicode_escape(&mut self) -> Option<char> {
        let hi = self.hex4()?;
        if !(0xD800..0xDC00).contains(&hi) {
            return Some(char::from_u32(hi).unwrap_or('\u{FFFD}'));
        }
        let save = self.i;
        if self.b.get(self.i..self.i + 2) == Some(b"\\u") {
            self.i += 2;
            if let Some(lo) = self.hex4().filter(|l| (0xDC00..0xE000).contains(l)) {
                return char::from_u32(0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00));
            }
            self.i = save; // not a low surrogate: leave it for the next escape
        }
        Some('\u{FFFD}')
    }
}

/// Streaming JSON writer. Commas are inserted automatically; a non-finite number is `null`.
pub struct JsonOut {
    buf: String,
    /// One entry per open container: has it received an element yet?
    started: Vec<bool>,
    after_key: bool,
}

impl JsonOut {
    pub fn new() -> Self {
        JsonOut {
            buf: String::new(),
            started: Vec::new(),
            after_key: false,
        }
    }

    fn comma(&mut self) {
        if let Some(s) = self.started.last_mut() {
            if std::mem::replace(s, true) {
                self.buf.push(',');
            }
        }
    }

    fn before_value(&mut self) {
        if !std::mem::take(&mut self.after_key) {
            self.comma();
        }
    }

    fn open(&mut self, c: char) {
        self.before_value();
        self.buf.push(c);
        self.started.push(false);
    }

    fn close(&mut self, c: char) {
        self.started.pop();
        self.buf.push(c);
    }

    pub fn obj_start(&mut self) {
        self.open('{');
    }
    pub fn obj_end(&mut self) {
        self.close('}');
    }
    pub fn arr_start(&mut self) {
        self.open('[');
    }
    pub fn arr_end(&mut self) {
        self.close(']');
    }

    pub fn key(&mut self, k: &str) {
        self.comma();
        escape_into(&mut self.buf, k);
        self.buf.push(':');
        self.after_key = true;
    }

    pub fn str(&mut self, s: &str) {
        self.before_value();
        escape_into(&mut self.buf, s);
    }

    pub fn num(&mut self, v: f64) {
        if v.is_finite() {
            self.before_value();
            let v = if v == 0.0 { 0.0 } else { v }; // -0.0 would print as "-0"
            let _ = write!(self.buf, "{v}");
        } else {
            self.null();
        }
    }

    pub fn int(&mut self, v: i64) {
        self.before_value();
        let _ = write!(self.buf, "{v}");
    }

    pub fn null(&mut self) {
        self.before_value();
        self.buf.push_str("null");
    }

    pub fn bool(&mut self, v: bool) {
        self.before_value();
        self.buf.push_str(if v { "true" } else { "false" });
    }

    pub fn finish(self) -> String {
        self.buf
    }
}

/// Quoted JSON string. Besides the mandatory escapes, DEL and U+0080-U+009F are escaped
/// so the output can never carry a terminal control character.
fn escape_into(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            _ => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    const BATTERY: &str = include_str!("../tests/fixtures/battery.json");

    fn get<'a>(v: &'a [(String, JsonVal)], k: &str) -> &'a JsonVal {
        &v.iter()
            .find(|(key, _)| key == k)
            .unwrap_or_else(|| panic!("{k} missing"))
            .1
    }

    #[test]
    fn scan_flat_reads_real_battery_fixture() {
        let v = scan_flat(BATTERY);
        assert_eq!(get(&v, "percentage"), &JsonVal::Num(74.0));
        assert_eq!(get(&v, "status"), &JsonVal::Str("DISCHARGING".into()));
        assert_eq!(get(&v, "present"), &JsonVal::Bool(true));
        assert_eq!(get(&v, "temperature"), &JsonVal::Num(23.6));
        assert_eq!(get(&v, "current"), &JsonVal::Num(-55500.0));
        assert_eq!(get(&v, "charge_counter"), &JsonVal::Num(3648940.0));
        assert_eq!(v.len(), 13);
    }

    #[test]
    fn scan_flat_garbage_returns_empty_not_panic() {
        for s in [
            "",
            "not json",
            "{",
            "[1,2]",
            "\0\u{1}\u{7f}",
            "{\"a\"",
            "}{",
            "{,}",
            "{\"a\":}",
        ] {
            assert!(scan_flat(s).is_empty(), "{s:?}");
        }
    }

    #[test]
    fn scan_flat_malformed_returns_what_parsed_so_far() {
        let v = scan_flat(r#"{"a":1,"b":"x","c":"unterminated"#);
        assert_eq!(v.len(), 2);
        let v = scan_flat(r#"{"a":1,"b":tru}"#);
        assert_eq!(v, vec![("a".to_string(), JsonVal::Num(1.0))]);
    }

    #[test]
    fn scan_flat_stops_at_nested_value() {
        let v = scan_flat(r#"{"a":1,"b":{"c":2},"d":3}"#);
        assert_eq!(v, vec![("a".to_string(), JsonVal::Num(1.0))]);
    }

    #[test]
    fn scan_flat_decodes_escapes_and_null() {
        let v = scan_flat(r#"{"s":"q\"\\\/\né😀","n":null,"f":false,"e":1e3}"#);
        assert_eq!(
            get(&v, "s"),
            &JsonVal::Str("q\"\\/\n\u{e9}\u{1F600}".into())
        );
        assert_eq!(get(&v, "n"), &JsonVal::Null);
        assert_eq!(get(&v, "f"), &JsonVal::Bool(false));
        assert_eq!(get(&v, "e"), &JsonVal::Num(1000.0));
    }

    #[test]
    fn scan_flat_unicode_escape_needs_four_hex_digits_not_a_sign() {
        // `u32::from_str_radix` alone would accept the `+` and decode this as 'A'
        assert!(scan_flat(r#"{"s":"\u+041"}"#).is_empty());
        assert!(scan_flat(r#"{"s":"\u-041"}"#).is_empty());
        assert!(scan_flat(r#"{"s":"\u00g1"}"#).is_empty());
        assert_eq!(
            get(&scan_flat(r#"{"s":"\u0041"}"#), "s"),
            &JsonVal::Str("A".into())
        );
    }

    #[test]
    fn scan_flat_joins_a_surrogate_pair_into_one_character() {
        // U+1F600 = D83D DE00; U+10000 = D800 DC00 and U+10FFFF = DBFF DFFF are the range ends
        for (esc, want) in [
            (r"\ud83d\ude00", "\u{1F600}"),
            (r"\ud800\udc00", "\u{10000}"),
            (r"\udbff\udfff", "\u{10FFFF}"),
            (r"\uD83D\uDE00x", "\u{1F600}x"),
        ] {
            let v = scan_flat(&format!(r#"{{"s":"{esc}"}}"#));
            assert_eq!(get(&v, "s"), &JsonVal::Str(want.into()), "{esc}");
        }
        // a high surrogate followed by something that is not a low one is not joined
        let v = scan_flat(r#"{"s":"\ud83d\u0041"}"#);
        assert_eq!(get(&v, "s"), &JsonVal::Str("\u{FFFD}A".into()));
    }

    #[test]
    fn scan_flat_lone_surrogate_becomes_replacement_char() {
        let v = scan_flat(r#"{"s":"\ud800x"}"#);
        assert_eq!(get(&v, "s"), &JsonVal::Str("\u{FFFD}x".into()));
    }

    #[test]
    fn scan_flat_lone_low_surrogate_becomes_replacement_char() {
        let v = scan_flat(r#"{"s":"\udc00x"}"#);
        assert_eq!(get(&v, "s"), &JsonVal::Str("\u{FFFD}x".into()));
    }

    #[test]
    fn scan_flat_input_over_64k_is_truncated() {
        let mut s = String::from("{\"first\":1,");
        s.push_str(&format!("\"pad\":\"{}\",", "é".repeat(40_000))); // multibyte straddles the cap
        s.push_str("\"late\":2}");
        assert!(s.len() > 65_536);
        let v = scan_flat(&s);
        assert!(v.iter().any(|(k, _)| k == "first"));
        assert!(!v.iter().any(|(k, _)| k == "late"));
    }

    #[test]
    fn json_out_escapes_quote_backslash_del_c1() {
        let mut j = JsonOut::new();
        j.str("a\"b\\c\u{7f}\u{85}\u{1}\n\t°😀");
        assert_eq!(j.finish(), "\"a\\\"b\\\\c\\u007f\\u0085\\u0001\\n\\t°😀\"");
    }

    #[test]
    fn json_out_commas_and_nesting() {
        let mut j = JsonOut::new();
        j.obj_start();
        j.key("a");
        j.arr_start();
        j.int(1);
        j.null();
        j.arr_end();
        j.key("b");
        j.str("x");
        j.obj_end();
        assert_eq!(j.finish(), r#"{"a":[1,null],"b":"x"}"#);
    }

    #[test]
    fn json_out_nested_objects_in_arrays_and_scalars() {
        let mut j = JsonOut::new();
        j.arr_start();
        for i in 0..2 {
            j.obj_start();
            j.key("i");
            j.int(i);
            j.key("ok");
            j.bool(i == 1);
            j.key("v");
            j.num(0.5);
            j.obj_end();
        }
        j.arr_end();
        assert_eq!(
            j.finish(),
            r#"[{"i":0,"ok":false,"v":0.5},{"i":1,"ok":true,"v":0.5}]"#
        );
    }

    #[test]
    fn json_out_keys_are_escaped_too() {
        let mut j = JsonOut::new();
        j.obj_start();
        j.key("a\"b");
        j.int(-7);
        j.obj_end();
        assert_eq!(j.finish(), r#"{"a\"b":-7}"#);
    }

    #[test]
    fn json_out_non_finite_number_is_null() {
        let mut j = JsonOut::new();
        j.arr_start();
        j.num(f64::NAN);
        j.num(f64::INFINITY);
        j.num(f64::NEG_INFINITY);
        j.num(1.0);
        j.arr_end();
        assert_eq!(j.finish(), "[null,null,null,1]");
    }

    #[test]
    fn json_out_roundtrips_through_scan_flat() {
        let mut j = JsonOut::new();
        j.obj_start();
        j.key("name");
        j.str("we\"ird\\\u{85}\n");
        j.key("n");
        j.num(12.25);
        j.obj_end();
        let v = scan_flat(&j.finish());
        assert_eq!(get(&v, "name"), &JsonVal::Str("we\"ird\\\u{85}\n".into()));
        assert_eq!(get(&v, "n"), &JsonVal::Num(12.25));
    }

    #[test]
    fn negative_zero_is_written_as_zero() {
        let mut j = JsonOut::new();
        j.arr_start();
        j.num(-0.0);
        j.num(0.0);
        j.num(-1.5);
        j.arr_end();
        assert_eq!(j.finish(), "[0,0,-1.5]");
    }

    #[test]
    fn scan_flat_needs_an_opening_brace() {
        assert!(scan_flat("\"a\":1}").is_empty());
        assert!(scan_flat("[\"a\":1]").is_empty());
    }
}
