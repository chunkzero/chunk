//! Names in Blood for names in TypeScript.

/// Words with a meaning of their own, and methods every value has.
const RESERVED: &[&str] = &[
    "all",
    "as",
    "assert",
    "break",
    "buf",
    "bundle",
    "catch",
    "clone",
    "const",
    "continue",
    "copy",
    "default",
    "defer",
    "dyn",
    "else",
    "enum",
    "errdefer",
    "extern",
    "fail",
    "fails",
    "false",
    "fn",
    "for",
    "fork",
    "from",
    "if",
    "impl",
    "in",
    "is",
    "layer",
    "let",
    "linear",
    "loop",
    "match",
    "move",
    "mut",
    "namespace",
    "needs",
    "priv",
    "prop",
    "provide",
    "pub",
    "quote",
    "race",
    "race_ok",
    "recur",
    "region",
    "requires",
    "ensures",
    "return",
    "scope",
    "self",
    "service",
    "shareable",
    "simd",
    "struct",
    "test",
    "trait",
    "true",
    "try",
    "type",
    "view",
    "where",
    "while",
    "with_timeout",
];

/// `highScore` and `high-score` are both `high_score`.
pub fn snake(name: &str) -> String {
    let words = words(name).join("_").to_lowercase();
    if words.starts_with(|first: char| first.is_ascii_alphabetic()) { words } else { format!("n{words}") }
}

/// `highScore` and `high-score` are both `HighScore`.
pub fn type_name(name: &str) -> String {
    let mut words = words(name);
    for word in &mut words {
        word.make_ascii_lowercase();
        word[..1].make_ascii_uppercase();
    }
    let name = words.concat();
    if name.starts_with(|first: char| first.is_ascii_alphabetic()) && name != "Self" {
        name
    } else {
        format!("N{name}")
    }
}

pub fn escape(name: &str) -> String {
    if RESERVED.contains(&name) { format!("r#{name}") } else { name.into() }
}

/// A string literal, unless Blood has no way to write it.
pub fn quote(value: &str) -> Option<String> {
    if value.chars().any(char::is_control) {
        return None;
    }
    Some(format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "$$")))
}

fn words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    for part in name.split(|c: char| !c.is_ascii_alphanumeric()) {
        let mut word = String::new();
        let mut chars = part.chars().peekable();
        while let Some(c) = chars.next() {
            // A capital starts a word after a small letter, or before one: `myURLPath` is `my_url_path`.
            let starts = c.is_ascii_uppercase()
                && (!word.ends_with(|last: char| last.is_ascii_uppercase())
                    || chars.peek().is_some_and(char::is_ascii_lowercase));
            if starts && !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            word.push(c);
        }
        if !word.is_empty() {
            words.push(word);
        }
    }
    words
}
