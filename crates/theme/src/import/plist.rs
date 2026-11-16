//! A small reader for XML property lists, enough for `.itermcolors`.
//!
//! Source: Apple's property-list DTD
//! (<http://www.apple.com/DTDs/PropertyList-1.0.dtd>, `PropertyList-1.0`):
//! `plist` holds one value; values are `dict` (alternating `key` and
//! value), `array`, `string`, `real`, `integer`, `true`, `false`, `date`
//! and `data`. XML syntax from XML 1.0 (Fifth Edition), W3C.
//!
//! Our own code rather than a crate (spec section 9.4 allows either): the
//! subset is small, and a hand-written reader lets us refuse what a
//! general XML parser would do with hostile input. It reads UTF-8 only;
//! skips the XML declaration, comments, processing instructions and an
//! external `DOCTYPE`; refuses any internal DTD subset or `ENTITY`
//! declaration (so no entity expansion, internal or external); resolves
//! only the five predefined entities and numeric character references;
//! limits nesting to [`MAX_DEPTH`] and the number of values to
//! [`MAX_NODES`]. CDATA sections are not supported (property lists from
//! iTerm2 do not use them).

/// Deepest nesting of `dict` and `array`.
const MAX_DEPTH: usize = 32;

/// Most values in one document.
const MAX_NODES: usize = 20_000;

/// A property-list value.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Dict(Vec<(String, Value)>),
    Array(Vec<Value>),
    String(String),
    Real(f64),
    Integer(i64),
    Bool(bool),
    /// `date` and `data`, kept as text (not needed for colours).
    Other,
}

/// Parses a document; the error says where (1-based line and column).
pub(crate) fn parse(text: &str) -> Result<Value, String> {
    let mut p = Parser {
        s: text,
        pos: 0,
        nodes: 0,
    };
    p.misc(true)?;
    let (name, empty) = p.open_tag()?;
    if name != "plist" {
        return Err(p.err(&format!("expected <plist>, found <{name}>")));
    }
    if empty {
        return Err(p.err("empty <plist>"));
    }
    p.misc(false)?;
    let value = p.value(0)?;
    p.misc(false)?;
    p.close_tag("plist")?;
    p.misc(false)?;
    if p.pos < p.s.len() {
        return Err(p.err("text after </plist>"));
    }
    Ok(value)
}

struct Parser<'a> {
    s: &'a str,
    pos: usize,
    nodes: usize,
}

impl Parser<'_> {
    fn err(&self, what: &str) -> String {
        let (l, c) = crate::format::line_col(self.s, self.pos);
        format!("{l}:{c}: {what}")
    }

    fn rest(&self) -> &str {
        &self.s[self.pos..]
    }

    fn skip_ws(&mut self) {
        let r = self.rest();
        self.pos += r.len() - r.trim_start_matches([' ', '\t', '\r', '\n']).len();
    }

    /// Skips white space, comments and processing instructions; in the
    /// prolog also the XML declaration and a `DOCTYPE` without an
    /// internal subset.
    fn misc(&mut self, prolog: bool) -> Result<(), String> {
        loop {
            self.skip_ws();
            let r = self.rest();
            if let Some(body) = r.strip_prefix("<!--") {
                let end = body
                    .find("-->")
                    .ok_or_else(|| self.err("unterminated comment"))?;
                self.pos += 4 + end + 3;
            } else if r.starts_with("<?") {
                let end = r.find("?>").ok_or_else(|| self.err("unterminated <?"))?;
                self.pos += end + 2;
            } else if r.starts_with("<!DOCTYPE") && prolog {
                let end = r
                    .find('>')
                    .ok_or_else(|| self.err("unterminated DOCTYPE"))?;
                if r[..end].contains('[') {
                    return Err(self.err("DTD declarations are not accepted"));
                }
                self.pos += end + 1;
            } else if r.starts_with("<!") {
                return Err(self.err("DTD declarations and CDATA are not accepted"));
            } else {
                return Ok(());
            }
        }
    }

    /// `<name attr="...">` or `<name/>`: the name and whether it was
    /// empty. Attributes are skipped.
    fn open_tag(&mut self) -> Result<(String, bool), String> {
        if !self.rest().starts_with('<') || self.rest().starts_with("</") {
            return Err(self.err("expected an element"));
        }
        self.pos += 1;
        let r = self.rest();
        let len = r
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .ok_or_else(|| self.err("unterminated tag"))?;
        let name = r[..len].to_owned();
        if name.is_empty() {
            return Err(self.err("empty tag name"));
        }
        self.pos += len;
        // Attributes: skip to `>` outside quotes.
        let mut quote: Option<char> = None;
        let mut prev = ' ';
        for (i, c) in self.rest().char_indices() {
            match (quote, c) {
                (Some(q), c) if c == q => quote = None,
                (Some(_), _) => {}
                (None, '"' | '\'') => quote = Some(c),
                (None, '<') => return Err(self.err("`<` inside a tag")),
                (None, '>') => {
                    self.pos += i + 1;
                    return Ok((name, prev == '/'));
                }
                _ => {}
            }
            prev = c;
        }
        Err(self.err("unterminated tag"))
    }

    fn close_tag(&mut self, name: &str) -> Result<(), String> {
        let r = self.rest();
        let want = format!("</{name}");
        if !r.starts_with(&want) {
            return Err(self.err(&format!("expected </{name}>")));
        }
        self.pos += want.len();
        self.skip_ws();
        if !self.rest().starts_with('>') {
            return Err(self.err(&format!("expected </{name}>")));
        }
        self.pos += 1;
        Ok(())
    }

    /// Character data up to the next `<`, with references resolved.
    fn text(&mut self) -> Result<String, String> {
        let r = self.rest();
        let len = r.find('<').unwrap_or(r.len());
        let raw = &r[..len];
        let out = unescape(raw).map_err(|e| self.err(&e))?;
        self.pos += len;
        Ok(out)
    }

    fn value(&mut self, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err(self.err("nested too deeply"));
        }
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(self.err("too many values"));
        }
        let (name, empty) = self.open_tag()?;
        match name.as_str() {
            "dict" => {
                let mut entries = Vec::new();
                if empty {
                    return Ok(Value::Dict(entries));
                }
                loop {
                    self.misc(false)?;
                    if self.rest().starts_with("</") {
                        self.close_tag("dict")?;
                        return Ok(Value::Dict(entries));
                    }
                    let (k, k_empty) = self.open_tag()?;
                    if k != "key" {
                        return Err(self.err(&format!("expected <key> in <dict>, found <{k}>")));
                    }
                    let key = if k_empty {
                        String::new()
                    } else {
                        let t = self.text()?;
                        self.close_tag("key")?;
                        t
                    };
                    self.misc(false)?;
                    let v = self.value(depth + 1)?;
                    entries.push((key, v));
                }
            }
            "array" => {
                let mut items = Vec::new();
                if empty {
                    return Ok(Value::Array(items));
                }
                loop {
                    self.misc(false)?;
                    if self.rest().starts_with("</") {
                        self.close_tag("array")?;
                        return Ok(Value::Array(items));
                    }
                    items.push(self.value(depth + 1)?);
                }
            }
            "true" | "false" => {
                if !empty {
                    self.skip_ws();
                    self.close_tag(&name)?;
                }
                Ok(Value::Bool(name == "true"))
            }
            "string" | "real" | "integer" | "date" | "data" => {
                let t = if empty {
                    String::new()
                } else {
                    let t = self.text()?;
                    self.close_tag(&name)?;
                    t
                };
                let at = self.err("");
                Ok(match name.as_str() {
                    "string" => Value::String(t),
                    "real" => Value::Real(
                        t.trim()
                            .parse::<f64>()
                            .map_err(|_| format!("{at}not a number in <real>"))?,
                    ),
                    "integer" => Value::Integer(
                        t.trim()
                            .parse::<i64>()
                            .map_err(|_| format!("{at}not an integer in <integer>"))?,
                    ),
                    _ => Value::Other,
                })
            }
            other => Err(self.err(&format!("unknown element <{}>", crate::format::clip(other)))),
        }
    }
}

/// Resolves `&lt;` `&gt;` `&amp;` `&quot;` `&apos;` and `&#N;` / `&#xH;`.
fn unescape(raw: &str) -> Result<String, String> {
    if !raw.contains('&') {
        return Ok(raw.to_owned());
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i + 1..];
        let end = rest
            .find(';')
            .filter(|&e| e <= 10)
            .ok_or("`&` without a reference")?;
        let name = &rest[..end];
        let c = match name {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let code = if let Some(h) = name.strip_prefix("#x") {
                    u32::from_str_radix(h, 16).ok()
                } else if let Some(d) = name.strip_prefix('#') {
                    d.parse::<u32>().ok()
                } else {
                    return Err(format!(
                        "unknown entity `&{};` (entities are not expanded)",
                        crate::format::clip(name)
                    ));
                };
                code.and_then(char::from_u32)
                    .ok_or("invalid character reference")?
            }
        };
        out.push(c);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values() {
        let doc = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><!-- c --><dict>
  <key>a &amp; b</key><real> 0.5 </real>
  <key>n</key><integer>-3</integer>
  <key>t</key><true/>
  <key>s</key><string>x&#x41;&#66;&lt;</string>
  <key>e</key><string/>
  <key>arr</key><array><false/><dict/></array>
</dict></plist>"#;
        let v = parse(doc).unwrap();
        assert_eq!(
            v,
            Value::Dict(vec![
                ("a & b".into(), Value::Real(0.5)),
                ("n".into(), Value::Integer(-3)),
                ("t".into(), Value::Bool(true)),
                ("s".into(), Value::String("xAB<".into())),
                ("e".into(), Value::String(String::new())),
                (
                    "arr".into(),
                    Value::Array(vec![Value::Bool(false), Value::Dict(vec![])])
                ),
            ])
        );
    }

    #[test]
    fn refusals() {
        for bad in [
            "<!DOCTYPE plist [<!ENTITY a \"b\">]><plist><string>&a;</string></plist>",
            "<plist><string>&a;</string></plist>",
            "<plist><![CDATA[x]]></plist>",
            "<plist><dict><string>x</string></dict></plist>",
            "<plist><string>x</string>",
            "<plist><string>x</string></plist>junk",
            "<html></html>",
            "<plist><real>x</real></plist>",
            "<plist><string>&#xD800;</string></plist>",
            "<plist><bogus/></plist>",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let deep = format!(
            "<plist>{}{}</plist>",
            "<array>".repeat(40),
            "</array>".repeat(40)
        );
        assert!(parse(&deep).unwrap_err().contains("deeply"));
    }
}
