//! Just enough of Apple's XML property lists to read what `hdiutil info
//! -plist` and `diskutil list -plist` print.

use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Dict(BTreeMap<String, Value>),
    Array(Vec<Value>),
    String(String),
    Integer(i64),
    Bool(bool),
    /// Real numbers, dates and data, as written.
    Other(String),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(d) => d.get(key),
            _ => None,
        }
    }

    pub fn str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn array(&self) -> &[Value] {
        match self {
            Value::Array(a) => a,
            _ => &[],
        }
    }

    #[cfg(test)]
    pub fn int(&self) -> Option<i64> {
        match self {
            Value::Integer(i) => Some(*i),
            _ => None,
        }
    }

    /// Every value under `key`, at any depth, in document order.
    pub fn find_all<'a>(&'a self, key: &str, out: &mut Vec<&'a Value>) {
        match self {
            Value::Dict(d) => {
                for (k, v) in d {
                    if k == key {
                        out.push(v);
                    }
                    v.find_all(key, out);
                }
            }
            Value::Array(a) => a.iter().for_each(|v| v.find_all(key, out)),
            _ => {}
        }
    }
}

/// Parses a property list; `None` if it is not one this reads.
pub(crate) fn parse(text: &str) -> Option<Value> {
    let mut p = Parser { s: text, at: 0 };
    p.skip_to("<plist")?;
    p.skip_to(">")?;
    p.value()
}

struct Parser<'a> {
    s: &'a str,
    at: usize,
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        &self.s[self.at..]
    }

    /// Moves past the next `pat`.
    fn skip_to(&mut self, pat: &str) -> Option<()> {
        let i = self.rest().find(pat)?;
        self.at += i + pat.len();
        Some(())
    }

    fn skip_space_and_comments(&mut self) {
        loop {
            let r = self.rest();
            let t = r.trim_start();
            self.at += r.len() - t.len();
            if t.starts_with("<!--") {
                if self.skip_to("-->").is_none() {
                    self.at = self.s.len();
                }
            } else {
                return;
            }
        }
    }

    /// The next tag: its name and whether it closes itself (`<true/>`).
    fn open_tag(&mut self) -> Option<(&'a str, bool)> {
        self.skip_space_and_comments();
        let r = self.rest();
        if !r.starts_with('<') || r.starts_with("</") {
            return None;
        }
        let end = r.find('>')?;
        let inner = &r[1..end];
        self.at += end + 1;
        let empty = inner.ends_with('/');
        let name = inner.trim_end_matches('/').split_whitespace().next()?;
        Some((name, empty))
    }

    /// Text up to `</name>`, unescaped, and past that tag.
    fn text_until_close(&mut self, name: &str) -> Option<String> {
        let close = format!("</{name}>");
        let i = self.rest().find(&close)?;
        let raw = &self.rest()[..i];
        self.at += i + close.len();
        Some(unescape(raw))
    }

    /// Whether `</name>` comes next (and moves past it if so).
    fn close_tag(&mut self, name: &str) -> bool {
        self.skip_space_and_comments();
        let close = format!("</{name}>");
        if self.rest().starts_with(&close) {
            self.at += close.len();
            true
        } else {
            false
        }
    }

    fn value(&mut self) -> Option<Value> {
        let (name, empty) = self.open_tag()?;
        Some(match name {
            "dict" => {
                let mut d = BTreeMap::new();
                if !empty {
                    while !self.close_tag("dict") {
                        let (k, _) = self.open_tag()?;
                        if k != "key" {
                            return None;
                        }
                        let key = self.text_until_close("key")?;
                        let v = self.value()?;
                        d.insert(key, v);
                    }
                }
                Value::Dict(d)
            }
            "array" => {
                let mut a = Vec::new();
                if !empty {
                    while !self.close_tag("array") {
                        a.push(self.value()?);
                    }
                }
                Value::Array(a)
            }
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            "string" if empty => Value::String(String::new()),
            _ if empty => Value::Other(String::new()),
            "string" => Value::String(self.text_until_close("string")?),
            "integer" => {
                let t = self.text_until_close("integer")?;
                Value::Integer(t.trim().parse().ok()?)
            }
            other => {
                let other = other.to_string();
                Value::Other(self.text_until_close(&other)?)
            }
        })
    }
}

fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';') else { break };
        let ent = &rest[1..end];
        let c = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if ent.starts_with("#x") => u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32),
            _ if ent.starts_with('#') => ent[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match c {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `hdiutil info -plist` prints, shortened.
    const HDIUTIL_INFO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>framework</key>
	<string>671.100.2</string>
	<key>images</key>
	<array>
		<dict>
			<key>image-path</key>
			<string>/private/var/run/nasdisk/games/disk.img</string>
			<key>image-type</key>
			<string>read/write raw &amp; plain</string>
			<key>removable</key>
			<false/>
			<key>system-entities</key>
			<array>
				<dict>
					<key>content-hint</key>
					<string>GUID_partition_scheme</string>
					<key>dev-entry</key>
					<string>/dev/disk5</string>
				</dict>
				<dict>
					<key>content-hint</key>
					<string>Apple_APFS</string>
					<key>dev-entry</key>
					<string>/dev/disk5s1</string>
				</dict>
			</array>
			<key>writeable</key>
			<true/>
			<key>size</key>
			<integer>68719476736</integer>
		</dict>
	</array>
</dict>
</plist>
"#;

    #[test]
    fn reads_hdiutil_info() {
        let v = parse(HDIUTIL_INFO).unwrap();
        let images = v.get("images").unwrap().array();
        assert_eq!(images.len(), 1);
        let i = &images[0];
        assert_eq!(i.get("image-path").and_then(Value::str), Some("/private/var/run/nasdisk/games/disk.img"));
        assert_eq!(i.get("image-type").and_then(Value::str), Some("read/write raw & plain"));
        assert_eq!(i.get("writeable"), Some(&Value::Bool(true)));
        assert_eq!(i.get("size").and_then(Value::int), Some(68_719_476_736));
        let mut devs = Vec::new();
        i.find_all("dev-entry", &mut devs);
        let devs: Vec<&str> = devs.iter().filter_map(|v| v.str()).collect();
        assert_eq!(devs, ["/dev/disk5", "/dev/disk5s1"]);
    }

    #[test]
    fn empty_and_odd_values() {
        let v = parse(
            "<plist><dict><key>a</key><array/><key>b</key><dict/><key>c</key><real>1.5</real>\
                       <key>d</key><string>x&#38;y&#x41;&bogus;</string><key>e</key><string/></dict></plist>",
        )
        .unwrap();
        assert_eq!(v.get("a"), Some(&Value::Array(vec![])));
        assert_eq!(v.get("b"), Some(&Value::Dict(BTreeMap::new())));
        assert_eq!(v.get("c"), Some(&Value::Other("1.5".into())));
        assert_eq!(v.get("d").and_then(Value::str), Some("x&yA&bogus;"));
        assert_eq!(v.get("e").and_then(Value::str), Some(""));
        assert!(parse("not a plist").is_none());
        assert!(parse("<plist><dict><key>a</key>").is_none());
    }
}
