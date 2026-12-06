use serde::{Deserialize, Serialize};
use std::cell::Cell;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Language {
    #[serde(rename = "fr")]
    French,
    #[default]
    #[serde(rename = "en")]
    English,
}

thread_local! {
    static LANGUAGE: Cell<Language> = const { Cell::new(Language::English) };
}

pub fn set_language(language: Language) {
    LANGUAGE.set(language);
}

pub fn is_english() -> bool {
    LANGUAGE.get() == Language::English
}

pub fn text<'a>(french: &'a str, english: &'a str) -> &'a str {
    if is_english() {
        english
    } else {
        french
    }
}

macro_rules! localized_format {
    ($french:literal, $english:literal $(, $argument:expr)* $(,)?) => {
        if $crate::locale::is_english() {
            format!($english $(, $argument)*)
        } else {
            format!($french $(, $argument)*)
        }
    };
}

pub(crate) use localized_format;
