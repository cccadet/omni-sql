//! The interface's languages: English, Portuguese (Brazil) and Simplified
//! Chinese, as the previous app had. A text is looked up by its English
//! wording, so the source reads as before: `t("Run")`, or with values
//! `tr!("Show {count} more", count = n)`. The other languages are
//! `locales/*.json` (English → translation), built into the executable; a
//! test checks that every text in the source has both translations.
//! The language is chosen in Settings; a new install starts in the system's.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

use omni_engine::Engine;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Language {
    English,
    PortugueseBrazil,
    SimplifiedChinese,
}

impl Language {
    pub const ALL: [Language; 3] = [Language::English, Language::PortugueseBrazil, Language::SimplifiedChinese];

    /// The tag the previous app saved (`en`, `pt-BR`, `zh-CN`).
    pub fn tag(self) -> &'static str {
        match self {
            Language::English => "en",
            Language::PortugueseBrazil => "pt-BR",
            Language::SimplifiedChinese => "zh-CN",
        }
    }

    /// The language's own name, as listed in Settings.
    pub fn name(self) -> &'static str {
        match self {
            Language::English => "English",
            Language::PortugueseBrazil => "Português (Brasil)",
            Language::SimplifiedChinese => "简体中文",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.tag().eq_ignore_ascii_case(tag))
    }

    /// A system locale such as `pt-BR`, `pt_PT` or `zh-Hans-CN`: Portuguese
    /// and Chinese map to the translations there are, anything else to English.
    pub fn from_locale(locale: &str) -> Self {
        let lower = locale.to_ascii_lowercase();
        if lower.starts_with("pt") {
            Language::PortugueseBrazil
        } else if lower.starts_with("zh") {
            Language::SimplifiedChinese
        } else {
            Language::English
        }
    }

    fn index(self) -> u8 {
        self as u8
    }

    fn from_index(i: u8) -> Self {
        Self::ALL.get(usize::from(i)).copied().unwrap_or(Language::English)
    }
}

/// Saved as the tag, under the same name the previous app used.
pub const SETTING: &str = "language";

/// The saved language; else the previous app's; else English for someone
/// coming from the previous app (it defaulted existing installs to English);
/// else the system's.
pub fn load(engine: &Engine) -> Language {
    if let Some(l) = engine.store().setting::<String>(SETTING).and_then(|t| Language::from_tag(&t)) {
        return l;
    }
    if let Some(l) = crate::settings::legacy::<String>(engine, "language").and_then(|t| Language::from_tag(&t)) {
        return l;
    }
    if engine.store().setting::<bool>("legacy_imported").unwrap_or(false) {
        return Language::English;
    }
    sys_locale::get_locale().map_or(Language::English, |l| Language::from_locale(&l))
}

static CURRENT: AtomicU8 = AtomicU8::new(0);

pub fn current() -> Language {
    Language::from_index(CURRENT.load(Ordering::Relaxed))
}

/// Switches the texts of this app and of the components (dialog buttons,
/// date pickers…). Views show it as they render again.
pub fn set(language: Language) {
    CURRENT.store(language.index(), Ordering::Relaxed);
    gpui_kit::component::set_locale(language.tag());
}

type Table = HashMap<&'static str, &'static str>;

fn parse(json: &'static str) -> Table {
    let map: HashMap<String, String> = serde_json::from_str(json).expect("locale file is valid JSON");
    // Loaded once per process and kept for its lifetime.
    map.into_iter().map(|(k, v)| (&*Box::leak(k.into_boxed_str()), &*Box::leak(v.into_boxed_str()))).collect()
}

fn table(language: Language) -> Option<&'static Table> {
    static PT_BR: OnceLock<Table> = OnceLock::new();
    static ZH_CN: OnceLock<Table> = OnceLock::new();
    match language {
        Language::English => None,
        Language::PortugueseBrazil => Some(PT_BR.get_or_init(|| parse(include_str!("../locales/pt-BR.json")))),
        Language::SimplifiedChinese => Some(ZH_CN.get_or_init(|| parse(include_str!("../locales/zh-CN.json")))),
    }
}

fn translate(language: Language, english: &'static str) -> &'static str {
    table(language).and_then(|t| t.get(english).copied()).unwrap_or(english)
}

/// `english` in the current language (English when there is no translation).
pub fn t(english: &'static str) -> &'static str {
    shortcuts(translate(current(), english))
}

/// Shortcuts in a text, as this platform has them (`workspace::primary!`).
#[cfg(not(target_os = "macos"))]
fn shortcuts(text: &'static str) -> &'static str {
    text
}

/// The texts say Ctrl and Alt; on macOS they are Cmd and Option.
#[cfg(target_os = "macos")]
fn shortcuts(text: &'static str) -> &'static str {
    static MAC: OnceLock<std::sync::Mutex<HashMap<&'static str, &'static str>>> = OnceLock::new();
    if !text.contains("Ctrl+") {
        return text;
    }
    let Ok(mut known) = MAC.get_or_init(Default::default).lock() else { return text };
    // Few texts, each kept once.
    known.entry(text).or_insert_with(|| text.replace("Ctrl+", "Cmd+").replace("Alt+", "Option+").leak())
}

/// Marks a text kept in a `const` table for translation where it is shown
/// (`t_dyn(item.title)`); the test reads it like `t("…")`.
pub const fn n(english: &'static str) -> &'static str {
    english
}

/// A text that is not a literal here, such as one marked with `n`.
pub fn t_dyn(english: &str) -> &str {
    table(current()).and_then(|t| t.get(english).copied()).unwrap_or(english)
}

/// Fills `{name}` in a translated text; used by `tr!`.
pub fn fill(text: &str, values: &[(&str, &dyn Display)]) -> String {
    let mut out = text.to_string();
    for (name, value) in values {
        out = out.replace(&format!("{{{name}}}"), &value.to_string());
    }
    out
}

/// `tr!("Show {count} more of {total}", count = n, total = m)`: `t` plus the values.
macro_rules! tr {
    ($english:literal $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::i18n::fill($crate::i18n::t($english), &[$((stringify!($name), &$value as &dyn ::std::fmt::Display)),*])
    };
}
pub(crate) use tr;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// The texts the source looks up: the literal right after `t(`, `tr!(` or `n(`.
    fn source_keys() -> BTreeSet<String> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut keys = BTreeSet::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "rs") || path.file_name().is_some_and(|n| n == "i18n.rs") {
                continue;
            }
            let src = std::fs::read_to_string(&path).unwrap();
            for opener in ["t(\"", "tr!(\"", "n(\""] {
                let mut rest = src.as_str();
                while let Some(at) = rest.find(opener) {
                    let before = rest[..at].chars().next_back();
                    rest = &rest[at + opener.len()..];
                    // `t(` preceded by an identifier character is another function (`get(`, `split(`).
                    if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                        continue;
                    }
                    keys.insert(literal(&mut rest).unwrap_or_else(|| panic!("unterminated text in {}", path.display())));
                }
            }
        }
        keys
    }

    /// Reads a Rust string literal's body up to its closing quote.
    fn literal(rest: &mut &str) -> Option<String> {
        let mut out = String::new();
        let mut chars = rest.char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => {
                    *rest = &rest[i + 1..];
                    return Some(out);
                }
                '\\' => match chars.next()?.1 {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    other => out.push(other),
                },
                c => out.push(c),
            }
        }
        None
    }

    fn placeholders(s: &str) -> BTreeSet<&str> {
        s.match_indices('{').filter_map(|(i, _)| s[i + 1..].find('}').map(|j| &s[i + 1..i + 1 + j])).collect()
    }

    /// Every text has both translations, with the same `{values}`, and the
    /// files hold nothing the source no longer uses.
    #[test]
    fn every_text_is_translated() {
        let keys = source_keys();
        assert!(keys.len() > 300, "found only {} texts: is the scan broken?", keys.len());
        for language in [Language::PortugueseBrazil, Language::SimplifiedChinese] {
            let table = table(language).unwrap();
            let missing: Vec<_> = keys.iter().filter(|k| !table.contains_key(k.as_str())).collect();
            assert!(missing.is_empty(), "{} lacks {} texts: {missing:#?}", language.tag(), missing.len());
            let unused: Vec<_> = table.keys().filter(|k| !keys.contains(**k)).collect();
            assert!(unused.is_empty(), "{} has texts the source does not use: {unused:#?}", language.tag());
            for (english, translated) in table {
                assert_eq!(placeholders(english), placeholders(translated), "{}: {english:?} → {translated:?}", language.tag());
                assert!(!translated.trim().is_empty(), "{}: empty translation for {english:?}", language.tag());
            }
        }
    }

    #[test]
    fn looks_up_and_fills_values() {
        assert_eq!(translate(Language::English, "Cancel"), "Cancel");
        assert_eq!(translate(Language::PortugueseBrazil, "Cancel"), "Cancelar");
        assert_eq!(translate(Language::SimplifiedChinese, "Cancel"), "取消");
        assert_eq!(translate(Language::PortugueseBrazil, "not a text of the app"), "not a text of the app");
        assert_eq!(fill("{n} of {total}", &[("n", &3), ("total", &"10")]), "3 of 10");
    }

    #[test]
    fn maps_system_locales() {
        assert_eq!(Language::from_locale("pt-BR"), Language::PortugueseBrazil);
        assert_eq!(Language::from_locale("pt_PT"), Language::PortugueseBrazil);
        assert_eq!(Language::from_locale("zh-Hans-CN"), Language::SimplifiedChinese);
        assert_eq!(Language::from_locale("en-US"), Language::English);
        assert_eq!(Language::from_locale("de-DE"), Language::English);
        assert_eq!(Language::from_tag("PT-br"), Some(Language::PortugueseBrazil));
    }
}
