//! A small JSON writer for the commands' `--json` output (programs such as
//! the nasdisk app read it). Writing only: nasdisk never reads JSON.

use std::collections::BTreeMap;
use std::path::Path;

/// A JSON value. Objects keep their keys in the order they were added.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl From<bool> for Json {
    fn from(v: bool) -> Json {
        Json::Bool(v)
    }
}

impl From<u32> for Json {
    fn from(v: u32) -> Json {
        Json::Int(v.into())
    }
}

impl From<u64> for Json {
    fn from(v: u64) -> Json {
        // Sizes and times fit an i64; JSON readers lose precision past 2^53
        // anyway.
        Json::Int(i64::try_from(v).unwrap_or(i64::MAX))
    }
}

impl From<f64> for Json {
    fn from(v: f64) -> Json {
        Json::Num(v)
    }
}

impl From<&str> for Json {
    fn from(v: &str) -> Json {
        Json::Str(v.to_string())
    }
}

impl From<String> for Json {
    fn from(v: String) -> Json {
        Json::Str(v)
    }
}

impl From<&Path> for Json {
    fn from(v: &Path) -> Json {
        Json::Str(v.to_string_lossy().into_owned())
    }
}

impl<T: Into<Json>> From<Option<T>> for Json {
    fn from(v: Option<T>) -> Json {
        v.map_or(Json::Null, Into::into)
    }
}

impl<T: Into<Json>> From<Vec<T>> for Json {
    fn from(v: Vec<T>) -> Json {
        Json::Arr(v.into_iter().map(Into::into).collect())
    }
}

/// Builds an object: `obj().add("name", "games").add("size", 5u64)`.
pub fn obj() -> Json {
    Json::Obj(Vec::new())
}

impl Json {
    /// Adds a key to an object (a no-op on anything else).
    pub fn add(mut self, key: &str, value: impl Into<Json>) -> Json {
        if let Json::Obj(v) = &mut self {
            v.push((key.to_string(), value.into()));
        }
        self
    }

    /// Two-space indented text, ending in a newline.
    pub fn pretty(&self) -> String {
        let mut s = String::new();
        self.write(&mut s, 0);
        s.push('\n');
        s
    }

    fn write(&self, out: &mut String, depth: usize) {
        let indent = |out: &mut String, d: usize| {
            out.push('\n');
            for _ in 0..d {
                out.push_str("  ");
            }
        };
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(n) => out.push_str(&n.to_string()),
            Json::Num(n) if n.is_finite() => {
                let mut t = format!("{n}");
                if !t.contains(['.', 'e', 'E']) {
                    t.push_str(".0");
                }
                out.push_str(&t);
            }
            Json::Num(_) => out.push_str("null"),
            Json::Str(s) => string(out, s),
            Json::Arr(v) if v.is_empty() => out.push_str("[]"),
            Json::Arr(v) => {
                out.push('[');
                for (i, x) in v.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    indent(out, depth + 1);
                    x.write(out, depth + 1);
                }
                indent(out, depth);
                out.push(']');
            }
            Json::Obj(v) if v.is_empty() => out.push_str("{}"),
            Json::Obj(v) => {
                out.push('{');
                for (i, (k, x)) in v.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    indent(out, depth + 1);
                    string(out, k);
                    out.push_str(": ");
                    x.write(out, depth + 1);
                }
                indent(out, depth);
                out.push('}');
            }
        }
    }
}

fn string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A status file's keys as an object: the raw numbers (keys ending in
/// `_bytes`, `_unix` or `_unix_ms`, and `pid`) as numbers, the rest as
/// text.
pub fn status_object(st: &BTreeMap<String, String>) -> Json {
    let mut o = obj();
    for (k, v) in st {
        let numeric = k == "pid" || k == "nas_outages" || crate::status::is_raw_key(k);
        o = match v.parse::<u64>() {
            Ok(n) if numeric => o.add(k, n),
            _ => o.add(k, v.as_str()),
        };
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_every_kind() {
        let j = obj()
            .add("name", "games")
            .add("size_bytes", 8u64 << 40)
            .add("ratio", 0.5)
            .add("whole", 2.0)
            .add("nothing", Json::Null)
            .add("missing", None::<u64>)
            .add("ok", true)
            .add("list", vec!["a", "b"])
            .add("empty", Vec::<u64>::new())
            .add("inner", obj().add("x", true));
        assert_eq!(
            j.pretty(),
            r#"{
  "name": "games",
  "size_bytes": 8796093022208,
  "ratio": 0.5,
  "whole": 2.0,
  "nothing": null,
  "missing": null,
  "ok": true,
  "list": [
    "a",
    "b"
  ],
  "empty": [],
  "inner": {
    "x": true
  }
}
"#
        );
    }

    #[test]
    fn escapes_strings() {
        let j = Json::from("C:\\ProgramData\\nasdisk\\a \"b\"\n\t\u{1}\u{7f}é");
        assert_eq!(j.pretty(), "\"C:\\\\ProgramData\\\\nasdisk\\\\a \\\"b\\\"\\n\\t\\u0001\\u007fé\"\n");
        assert_eq!(Json::Num(f64::NAN).pretty(), "null\n");
        assert_eq!(Json::from(u64::MAX).pretty(), format!("{}\n", i64::MAX));
    }

    #[test]
    fn status_numbers_stay_numbers() {
        let st = crate::status::parse_status(
            "# x\nname = games\npid = 42\nlog_used_bytes = 1024\nupdated_unix = 5\nlog = 1.0 MiB of 4.0 MiB used\n\
             detached_unix_ms = 7\nnas_outages = 3\nversion = 0.1.0\n",
        );
        let j = status_object(&st).pretty();
        for want in [
            "\"pid\": 42",
            "\"log_used_bytes\": 1024",
            "\"updated_unix\": 5",
            "\"detached_unix_ms\": 7",
            "\"nas_outages\": 3",
            "\"version\": \"0.1.0\"",
            "\"log\": \"1.0 MiB of 4.0 MiB used\"",
        ] {
            assert!(j.contains(want), "{want} in {j}");
        }
    }
}
