//! Just enough of Herdr's config.toml to check and make the two edits Morse
//! needs: native sound off and `$morse` in every Agent row layout. It reads
//! keys, multi-line arrays and inline tables, and refuses anything it cannot
//! place an edit in exactly, so a setup never guesses.

const MORSE: &str = "\"$morse\"";
const DEFAULT_ROWS: &str =
    "[\n  [\"state_icon\", \"$morse\", \"machine\", \"workspace\", \"tab\"],\n  [\"agent\"],\n]";

struct Entry {
    section: String,
    key: String,
    /// Byte range of the raw value.
    start: usize,
    end: usize,
    /// The value without comments or whitespace outside strings.
    clean: String,
}

struct Doc {
    entries: Vec<Entry>,
    /// Section name and the byte offset just past its header line.
    headers: Vec<(String, usize)>,
}

fn normalize(key: &str) -> String {
    key.split('.')
        .map(|part| part.trim().trim_matches(|c| c == '"' || c == '\''))
        .collect::<Vec<_>>()
        .join(".")
}

fn line_end(text: &str, from: usize) -> usize {
    text[from..].find('\n').map_or(text.len(), |i| from + i + 1)
}

fn parse(text: &str) -> Result<Doc, String> {
    if text.contains("\"\"\"") || text.contains("'''") {
        return Err("multi-line strings are not supported".into());
    }
    let bytes = text.as_bytes();
    let (mut entries, mut headers) = (Vec::new(), Vec::new());
    let mut section = String::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'#' => i = line_end(text, i),
            b'[' => {
                let close = text[i..]
                    .find(']')
                    .map(|j| i + j)
                    .ok_or("unclosed table header")?;
                let name = text[i..close].trim_start_matches('[');
                section = if text[i..].starts_with("[[") {
                    format!("[[{}]]", normalize(name))
                } else {
                    normalize(name)
                };
                i = line_end(text, close);
                headers.push((section.clone(), i));
            }
            _ => {
                let eq = text[i..]
                    .find('=')
                    .map(|j| i + j)
                    .ok_or("key without value")?;
                if text[i..eq].contains('\n') {
                    return Err("key without value".into());
                }
                let key = normalize(&text[i..eq]);
                let start = eq + 1;
                let (end, clean) = scan_value(text, start)?;
                entries.push(Entry {
                    section: section.clone(),
                    key,
                    start,
                    end,
                    clean,
                });
                i = end;
            }
        }
    }
    Ok(Doc { entries, headers })
}

/// Scan one value starting after `=`, through nested arrays and tables.
fn scan_value(text: &str, start: usize) -> Result<(usize, String), String> {
    let bytes = text.as_bytes();
    let (mut depth, mut i, mut clean) = (0i32, start, String::new());
    while i < bytes.len() {
        let c = bytes[i];
        match c {
            b'"' | b'\'' => {
                let from = i;
                i += 1;
                while i < bytes.len() && bytes[i] != c {
                    if c == b'"' && bytes[i] == b'\\' {
                        i += 1;
                    }
                    if bytes.get(i) == Some(&b'\n') {
                        return Err("unterminated string".into());
                    }
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err("unterminated string".into());
                }
                i += 1;
                clean.push_str(&text[from..i]);
                continue;
            }
            b'#' => {
                i = line_end(text, i) - 1;
                continue;
            }
            b'[' | b'{' => depth += 1,
            b']' | b'}' => depth -= 1,
            b'\n' if depth == 0 => return Ok((i, clean)),
            _ => {}
        }
        if !c.is_ascii_whitespace() {
            clean.push(c as char);
        }
        i += 1;
    }
    if depth != 0 {
        return Err("unclosed array or table".into());
    }
    Ok((i, clean))
}

impl Doc {
    /// Entries for `path` written as a section, a dotted key, or a mix.
    fn find(&self, path: &str) -> Vec<&Entry> {
        self.entries
            .iter()
            .filter(|e| {
                let full = if e.section.is_empty() {
                    e.key.clone()
                } else {
                    format!("{}.{}", e.section, e.key)
                };
                full == path
            })
            .collect()
    }
    fn under(&self, prefix: &str) -> Vec<(String, &Entry)> {
        self.entries
            .iter()
            .filter_map(|e| {
                let full = if e.section.is_empty() {
                    e.key.clone()
                } else {
                    format!("{}.{}", e.section, e.key)
                };
                full.strip_prefix(prefix)
                    .and_then(|rest| rest.strip_prefix('.'))
                    .map(|rest| (rest.to_owned(), e))
            })
            .collect()
    }
    fn header(&self, name: &str) -> Option<usize> {
        self.headers.iter().find(|(n, _)| n == name).map(|h| h.1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sound {
    Off,
    On,
}

fn sound(doc: &Doc) -> Result<Sound, String> {
    if let Some(e) = doc.find("ui.sound.enabled").first() {
        return match e.clean.as_str() {
            "false" => Ok(Sound::Off),
            "true" => Ok(Sound::On),
            other => Err(format!("ui.sound.enabled = {other}")),
        };
    }
    if !doc.find("ui.sound").is_empty() || !doc.find("ui").is_empty() {
        return Err("ui.sound is an inline table".into());
    }
    Ok(Sound::On)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Layout {
    /// `rows` or `rows_by_agent.<agent>`.
    pub name: String,
    pub has_morse: bool,
}

fn layouts(doc: &Doc) -> Result<Vec<Layout>, String> {
    if !doc.find("ui.sidebar.agents.rows_by_agent").is_empty()
        || !doc.find("ui.sidebar.agents").is_empty()
        || !doc.find("ui.sidebar").is_empty()
    {
        return Err("Agent rows are in an inline table".into());
    }
    let rows = doc.find("ui.sidebar.agents.rows");
    let mut out = vec![Layout {
        name: "rows".into(),
        has_morse: rows.first().is_some_and(|e| e.clean.contains(MORSE)),
    }];
    for (agent, e) in doc.under("ui.sidebar.agents.rows_by_agent") {
        out.push(Layout {
            name: format!("rows_by_agent.{agent}"),
            has_morse: e.clean.contains(MORSE),
        });
    }
    Ok(out)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    pub sound: Sound,
    pub layouts: Vec<Layout>,
}

pub fn check(text: &str) -> Result<Report, String> {
    let doc = parse(text)?;
    Ok(Report {
        sound: sound(&doc)?,
        layouts: layouts(&doc)?,
    })
}

/// Where to put `"$morse"` in one row layout: after the first `state_icon`,
/// or first in the first row when there is none.
fn morse_insert(text: &str, e: &Entry) -> Result<(usize, &'static str), String> {
    let bytes = text.as_bytes();
    let (mut depth, mut i, mut row) = (0i32, e.start, None);
    let mut table: Option<usize> = None;
    while i < e.end {
        match bytes[i] {
            b'"' | b'\'' => {
                let q = bytes[i];
                let from = i;
                i += 1;
                while bytes[i] != q {
                    if q == b'"' && bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                if &text[from + 1..i] == "state_icon" {
                    if depth == 2 {
                        return Ok((i + 1, ", \"$morse\""));
                    }
                    if depth == 3 {
                        table = Some(depth as usize);
                    }
                }
            }
            b'#' => i = line_end(text, i) - 1,
            b'[' => {
                depth += 1;
                if depth == 2 && row.is_none() {
                    row = Some(i + 1);
                }
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if table.take().is_some() {
                    return Ok((i + 1, ", \"$morse\""));
                }
            }
            b']' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    row.map(|at| (at, "\"$morse\", "))
        .ok_or_else(|| "a row layout has no rows".into())
}

/// The config with native sound off and `$morse` in every Agent layout.
pub fn setup(text: &str) -> Result<String, String> {
    let doc = parse(text)?;
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    match doc.find("ui.sound.enabled").first() {
        Some(e) if e.clean == "false" => {}
        Some(e) if e.clean == "true" => {
            let at = e.start + text[e.start..e.end].find("true").unwrap_or(0);
            edits.push((at, at + 4, "false".into()));
        }
        Some(e) => return Err(format!("ui.sound.enabled = {}", e.clean)),
        None => {
            sound(&doc)?;
            match doc.header("ui.sound") {
                Some(at) => edits.push((at, at, "enabled = false\n".into())),
                None => edits.push((
                    text.len(),
                    text.len(),
                    "\n[ui.sound]\nenabled = false\n".into(),
                )),
            }
        }
    }
    layouts(&doc)?;
    match doc.find("ui.sidebar.agents.rows").first() {
        Some(e) if e.clean.contains(MORSE) => {}
        Some(e) => {
            let (at, insert) = morse_insert(text, e)?;
            edits.push((at, at, insert.into()));
        }
        None => match doc.header("ui.sidebar.agents") {
            Some(at) => edits.push((at, at, format!("rows = {DEFAULT_ROWS}\n"))),
            None => edits.push((
                text.len(),
                text.len(),
                format!("\n[ui.sidebar.agents]\nrows = {DEFAULT_ROWS}\n"),
            )),
        },
    }
    for (_, e) in doc.under("ui.sidebar.agents.rows_by_agent") {
        if !e.clean.contains(MORSE) {
            let (at, insert) = morse_insert(text, e)?;
            edits.push((at, at, insert.into()));
        }
    }
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut out = text.to_owned();
    for (start, end, insert) in edits {
        // Appending after a file without a final newline.
        let insert = if start == out.len() && !out.is_empty() && !out.ends_with('\n') {
            format!("\n{insert}")
        } else {
            insert
        };
        out.replace_range(start..end, &insert);
    }
    let after = check(&out)?;
    if after.sound != Sound::Off || after.layouts.iter().any(|l| !l.has_morse) {
        return Err("could not place every edit".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_gets_both_sections() {
        let out = setup("").unwrap();
        assert!(out.contains("[ui.sound]\nenabled = false\n"));
        assert!(out.contains("\"state_icon\", \"$morse\", \"machine\""));
        assert_eq!(setup(&out).unwrap(), out);
    }

    #[test]
    fn existing_values_are_edited_in_place() {
        let text = "# mine\n[ui.sound]\nenabled = true # loud\ndone_path = \"d.mp3\"\n\n[ui.sidebar.agents]\nrow_gap = 1\nrows = [\n  [\"state_icon\", \"agent\"], # first\n  [\"workspace\"],\n]\n\n[ui.sidebar.agents.rows_by_agent]\nclaude = [[{ token = \"state_icon\", fg = \"red\" }, \"agent\"]]\npi = [[\"agent\"]]\n";
        let out = setup(text).unwrap();
        assert!(out.contains("enabled = false # loud\n"));
        assert!(out.contains("[\"state_icon\", \"$morse\", \"agent\"], # first"));
        assert!(out.contains(
            "claude = [[{ token = \"state_icon\", fg = \"red\" }, \"$morse\", \"agent\"]]"
        ));
        assert!(out.contains("pi = [[\"$morse\", \"agent\"]]"));
        assert_eq!(setup(&out).unwrap(), out);
    }

    #[test]
    fn dotted_keys_and_missing_rows() {
        let text = "ui.sound.enabled = false\n[ui.sidebar.agents]\nrow_gap = 0\n";
        let report = check(text).unwrap();
        assert_eq!(report.sound, Sound::Off);
        assert!(!report.layouts[0].has_morse);
        let out = setup(text).unwrap();
        assert!(out.starts_with("ui.sound.enabled = false\n[ui.sidebar.agents]\nrows = [\n"));
    }

    #[test]
    fn commented_morse_does_not_count() {
        let text = "[ui.sidebar.agents]\nrows = [\n  [\"state_icon\"], # \"$morse\"\n]\n";
        assert!(!check(text).unwrap().layouts[0].has_morse);
    }

    #[test]
    fn refuses_what_it_cannot_edit_exactly() {
        assert!(setup("[ui]\nsound = { enabled = true }\n").is_err());
        assert!(setup("[ui.sidebar]\nagents = { rows = [[\"agent\"]] }\n").is_err());
        assert!(setup("x = \"\"\"\nmulti\n\"\"\"\n").is_err());
        assert!(setup("[ui.sound]\nenabled = maybe\n").is_err());
    }
}
