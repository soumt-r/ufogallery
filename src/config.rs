//! `UfoGallery.toml` next to the exe, read once at start. A small reader for
//! the subset we use: `key = value` with strings ("..." or '...'), numbers,
//! booleans and arrays of strings (which may span lines), plus # comments.

use std::collections::HashMap;
use std::path::PathBuf;

use crate::NAME;

pub struct Settings {
    pub folder: PathBuf,
    pub scale: f32,
    /// Subfolders to skip: a folder name (any depth) or a path inside `folder`.
    pub ignore: Vec<String>,
    pub animations: bool,
}

const TEMPLATE: &str = "\
# UFO Gallery settings. Restart the add-on after a change.

# Photo folder to watch, with its subfolders.
# Empty: the folder set in VRChat, else Pictures\\VRChat.
# Use single quotes for Windows paths: folder = 'D:\\Photos\\VRChat'
folder = ''

# Subfolders to skip: a folder name (skipped wherever it is) or a path
# inside the photo folder, like '2024-01'.
ignore = ['Framed']

# Panel size (1 = 1200 x 869 px).
scale = 1.0

# Slides and fades. false: everything changes at once.
animations = true
";

#[derive(Debug, PartialEq)]
pub enum Value {
    Str(String),
    Num(f64),
    Bool(bool),
    List(Vec<String>),
}

pub fn path() -> PathBuf {
    let dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_default();
    dir.join(format!("{NAME}.toml"))
}

pub fn read(args: &[String]) -> Settings {
    let p = path();
    let text = std::fs::read_to_string(&p).unwrap_or_else(|_| {
        let _ = std::fs::write(&p, TEMPLATE.replace('\n', "\r\n"));
        TEMPLATE.to_string()
    });
    let v = parse(&text);
    let mut folder = match v.get("folder") {
        Some(Value::Str(s)) => s.clone(),
        _ => String::new(),
    };
    let scale = match v.get("scale") {
        Some(Value::Num(n)) => *n as f32,
        _ => 1.0,
    };
    let ignore = match v.get("ignore") {
        Some(Value::List(l)) => l.clone(),
        Some(Value::Str(s)) if !s.is_empty() => vec![s.clone()],
        _ => Vec::new(),
    };
    let animations = !matches!(v.get("animations"), Some(Value::Bool(false)));
    if let Some(i) = args.iter().position(|a| a == "--folder") {
        if let Some(f) = args.get(i + 1) {
            folder = f.clone();
        }
    }
    let folder = if folder.trim().is_empty() { crate::photos::default_folder() } else { PathBuf::from(expand_env(folder.trim())) };
    Settings { folder, scale: scale.clamp(0.4, 3.0), ignore, animations }
}

/// `%USERPROFILE%\Pictures` style variables.
fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(a) = rest.find('%') {
        let Some(b) = rest[a + 1..].find('%') else { break };
        out.push_str(&rest[..a]);
        let var = &rest[a + 1..a + 1 + b];
        out.push_str(&std::env::var(var).unwrap_or_else(|_| format!("%{var}%")));
        rest = &rest[a + 2 + b..];
    }
    out.push_str(rest);
    out
}

/// Top-level `key = value` pairs. Unknown syntax is skipped, never fatal.
pub fn parse(text: &str) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let key = k.trim().trim_matches('"').to_string();
        let mut v = v.trim().to_string();
        // An array may go on over several lines until its ']'.
        if v.starts_with('[') {
            while !array_closed(&v) {
                let Some(more) = lines.next() else { break };
                v.push('\n');
                v.push_str(more);
            }
        }
        if let Some(val) = value(&v) {
            out.insert(key, val);
        }
    }
    out
}

fn array_closed(v: &str) -> bool {
    let mut chars = v.chars().peekable();
    let mut depth = 0;
    while let Some(c) = chars.next() {
        match c {
            '"' | '\'' => {
                let _ = string_body(c, &mut chars);
            }
            '#' => {
                while chars.peek().is_some_and(|&c| c != '\n') {
                    chars.next();
                }
            }
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// The rest of a string after its opening quote, up to the closing one.
fn string_body(q: char, chars: &mut std::iter::Peekable<std::str::Chars>) -> Option<String> {
    let mut s = String::new();
    while let Some(c) = chars.next() {
        if c == q {
            return Some(s);
        }
        if c == '\\' && q == '"' {
            match chars.next()? {
                'n' => s.push('\n'),
                't' => s.push('\t'),
                'u' => {
                    let h: String = chars.by_ref().take(4).collect();
                    s.push(char::from_u32(u32::from_str_radix(&h, 16).ok()?)?);
                }
                c => s.push(c),
            }
        } else {
            s.push(c);
        }
    }
    None
}

fn value(v: &str) -> Option<Value> {
    let mut chars = v.chars().peekable();
    match chars.next()? {
        q @ ('"' | '\'') => string_body(q, &mut chars).map(Value::Str),
        '[' => {
            let mut list = Vec::new();
            while let Some(c) = chars.next() {
                match c {
                    q @ ('"' | '\'') => list.push(string_body(q, &mut chars)?),
                    ']' => break,
                    '#' => {
                        while chars.peek().is_some_and(|&c| c != '\n') {
                            chars.next();
                        }
                    }
                    _ => {}
                }
            }
            Some(Value::List(list))
        }
        _ => {
            let word = v.split('#').next()?.trim();
            match word {
                "true" => Some(Value::Bool(true)),
                "false" => Some(Value::Bool(false)),
                w => w.replace('_', "").parse().ok().map(Value::Num),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_parses() {
        let v = parse(TEMPLATE);
        assert_eq!(v.get("folder"), Some(&Value::Str(String::new())));
        assert_eq!(v.get("ignore"), Some(&Value::List(vec!["Framed".into()])));
        assert_eq!(v.get("scale"), Some(&Value::Num(1.0)));
        assert_eq!(v.get("animations"), Some(&Value::Bool(true)));
    }

    #[test]
    fn strings_arrays_comments() {
        let t = "folder = 'D:\\Photos\\VRChat' # mine\n\
                 a = \"C:\\\\x\\\"y\"\n\
                 ignore = [\n  'Framed', # my tool\n  \"2024-01\",\n]\n\
                 scale = 1.25\n\
                 on = true\n";
        let v = parse(t);
        assert_eq!(v.get("folder"), Some(&Value::Str("D:\\Photos\\VRChat".into())));
        assert_eq!(v.get("a"), Some(&Value::Str("C:\\x\"y".into())));
        assert_eq!(v.get("ignore"), Some(&Value::List(vec!["Framed".into(), "2024-01".into()])));
        assert_eq!(v.get("scale"), Some(&Value::Num(1.25)));
        assert_eq!(v.get("on"), Some(&Value::Bool(true)));
    }
}
