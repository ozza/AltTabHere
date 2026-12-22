use std::sync::atomic::{AtomicU32, Ordering};

pub struct Locale {
    /// Language name, written in the language itself.
    pub name: &'static str,
    text: &'static str,
}

/// The first entry is the default language.
pub const LOCALES: [Locale; 2] = [
    Locale { name: "English", text: include_str!("../locales/en.txt") },
    Locale { name: "Türkçe", text: include_str!("../locales/tr.txt") },
];

static CURRENT: AtomicU32 = AtomicU32::new(0);

pub fn current() -> u32 {
    CURRENT.load(Ordering::Relaxed)
}

pub fn set_current(index: u32) {
    if (index as usize) < LOCALES.len() {
        CURRENT.store(index, Ordering::Relaxed);
    }
}

fn lookup(text: &'static str, key: &str) -> Option<&'static str> {
    text.lines()
        .filter_map(|line| line.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v)
}

pub fn tr(key: &'static str) -> &'static str {
    lookup(LOCALES[current() as usize].text, key).unwrap_or(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(text: &'static str) -> Vec<&'static str> {
        text.lines().filter_map(|l| l.split_once('=')).map(|(k, _)| k).collect()
    }

    #[test]
    fn all_locales_have_the_same_keys() {
        for locale in &LOCALES[1..] {
            assert_eq!(keys(LOCALES[0].text), keys(locale.text), "{}", locale.name);
        }
    }

    #[test]
    fn no_text_is_empty() {
        for line in LOCALES.iter().flat_map(|l| l.text.lines()) {
            assert!(line.split_once('=').is_some_and(|(_, v)| !v.trim().is_empty()), "{line}");
        }
    }

    #[test]
    fn unknown_language_number_is_ignored() {
        set_current(99);
        assert_eq!(current(), 0);
    }

    #[test]
    fn keep_apps_menu_is_translated() {
        let keys = [
            "keep_apps", "place_open", "place_display", "place_wake", "any_monitor",
            "main_monitor", "not_connected", "no_apps", "wake_countdown", "countdown_length",
            "seconds", "move_now", "countdown_title", "cancel",
        ];
        for locale in &LOCALES {
            for key in keys {
                assert!(lookup(locale.text, key).is_some(), "{} {key}", locale.name);
            }
        }
    }

    #[test]
    fn default_language_is_english() {
        assert_eq!(tr("exit"), "Exit");
    }
}
