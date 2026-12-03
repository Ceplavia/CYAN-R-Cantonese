// Character standard / variant conversion — mirrors CharacterStandard.cpp.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::db::ImeDatabase;
use crate::phrases::{MUTILATED_PHRASES, PRC_GENERAL_PHRASES};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CharacterVariant {
        Traditional = 1,
        HongKong = 2,
        Taiwan = 3,
        Simplified = 4,
}

impl CharacterVariant {
        pub fn from_raw(value: u32) -> Self {
                match value {
                        2 => Self::HongKong,
                        3 => Self::Taiwan,
                        4 => Self::Simplified,
                        _ => Self::Traditional,
                }
        }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CharacterStandard {
        Preset = 1,
        Custom = 2,
        Inherited = 3,
        Etymology = 4,
        OpenCC = 5,
        HongKong = 6,
        Taiwan = 7,
        PRCGeneral = 8,
        AncientBooksPublishing = 9,
        Mutilated = 51,
}

impl CharacterStandard {
        pub fn variant_table_name(&self) -> &'static str {
                match self {
                        Self::Inherited => "variant_old",
                        Self::HongKong => "variant_hk",
                        Self::Taiwan => "variant_tw",
                        Self::PRCGeneral => "variant_prc",
                        Self::AncientBooksPublishing => "variant_abp",
                        Self::Mutilated => "variant_sim",
                        _ => "",
                }
        }

        pub fn is_mutilated(&self) -> bool {
                *self == Self::Mutilated
        }
}

pub fn standard_for_variant(variant: CharacterVariant) -> CharacterStandard {
        match variant {
                CharacterVariant::Traditional => CharacterStandard::Preset,
                CharacterVariant::HongKong => CharacterStandard::HongKong,
                CharacterVariant::Taiwan => CharacterStandard::Taiwan,
                CharacterVariant::Simplified => CharacterStandard::Mutilated,
        }
}

pub fn is_ideographic_code_point(code_point: u32) -> bool {
        matches!(
                code_point,
                0x4E00..=0x9FFF
                        | 0x3400..=0x4DBF
                        | 0x20000..=0x2A6DF
                        | 0x2A700..=0x2B73F
                        | 0x2B740..=0x2B81F
                        | 0x2B820..=0x2CEAF
                        | 0x2CEB0..=0x2EBEF
                        | 0x30000..=0x3134F
                        | 0x31350..=0x323AF
                        | 0x2EBF0..=0x2EE5F
                        | 0x323B0..=0x33479
                        | 0x3007
                        | 0x2E80..=0x2E99
                        | 0x2E9B..=0x2EF3
                        | 0x2F00..=0x2FD5
                        | 0xF900..=0xFA6D
                        | 0xFA70..=0xFAD9
                        | 0x2F800..=0x2FA1D
        )
}

const MIN_PHRASE_LENGTH: usize = 2;

struct PhraseTable {
        map: HashMap<&'static str, &'static str>,
        max_len: usize,
}

fn build_phrase_table(phrases: &'static [(&'static str, &'static str)]) -> PhraseTable {
        let mut map = HashMap::with_capacity(phrases.len());
        let mut max_len = MIN_PHRASE_LENGTH;
        for &(source, target) in phrases {
                map.entry(source).or_insert(target);
                max_len = max_len.max(source.chars().count());
        }
        PhraseTable { map, max_len }
}

fn prc_general_table() -> &'static PhraseTable {
        static TABLE: OnceLock<PhraseTable> = OnceLock::new();
        TABLE.get_or_init(|| build_phrase_table(PRC_GENERAL_PHRASES))
}

fn mutilated_table() -> &'static PhraseTable {
        static TABLE: OnceLock<PhraseTable> = OnceLock::new();
        TABLE.get_or_init(|| build_phrase_table(MUTILATED_PHRASES))
}

fn convert_char(map: &HashMap<u32, u32>, c: char) -> char {
        let code = c as u32;
        if !is_ideographic_code_point(code) {
                return c;
        }
        map.get(&code).and_then(|&target| char::from_u32(target)).unwrap_or(c)
}

/// Greedy phrase-aware conversion: match longest phrase first, then per-scalar lookup.
fn greedy_phrase_convert(map: &HashMap<u32, u32>, text: &str, chars: &[char], table: &PhraseTable) -> String {
        let mut byte_offsets: Vec<usize> = Vec::with_capacity(chars.len() + 1);
        for (idx, _) in text.char_indices() {
                byte_offsets.push(idx);
        }
        byte_offsets.push(text.len());

        let mut result = String::with_capacity(text.len());
        let mut index = 0;
        while index < chars.len() {
                let remaining = chars.len() - index;
                let limit = table.max_len.min(remaining);
                let mut matched = false;
                for length in (MIN_PHRASE_LENGTH..=limit).rev() {
                        let slice = &text[byte_offsets[index]..byte_offsets[index + length]];
                        if let Some(&replacement) = table.map.get(slice) {
                                result.push_str(replacement);
                                index += length;
                                matched = true;
                                break;
                        }
                }
                if !matched {
                        result.push(convert_char(map, chars[index]));
                        index += 1;
                }
        }
        result
}

/// Convert candidate text to the desired character standard.
/// Preset/Custom/Etymology/OpenCC are pass-through.
pub fn convert_text(database: &ImeDatabase, text: &str, standard: CharacterStandard) -> String {
        match standard {
                CharacterStandard::Preset | CharacterStandard::Custom | CharacterStandard::Etymology | CharacterStandard::OpenCC => {
                        return text.to_string();
                }
                _ => {}
        }

        if text.is_empty() {
                return String::new();
        }

        database
                .with_variant_map(standard, |map| match standard {
                        CharacterStandard::PRCGeneral | CharacterStandard::Mutilated => {
                                let table = if standard == CharacterStandard::PRCGeneral {
                                        prc_general_table()
                                } else {
                                        mutilated_table()
                                };
                                let chars: Vec<char> = text.chars().collect();
                                if chars.len() == 1 {
                                        return convert_char(map, chars[0]).to_string();
                                }
                                if let Some(&replacement) = table.map.get(text) {
                                        return replacement.to_string();
                                }
                                if chars.len() == 2 {
                                        let mut out = String::with_capacity(text.len());
                                        for c in chars {
                                                out.push(convert_char(map, c));
                                        }
                                        return out;
                                }
                                greedy_phrase_convert(map, text, &chars, table)
                        }
                        _ => text.chars().map(|c| convert_char(map, c)).collect(),
                })
                .unwrap_or_else(|| text.to_string())
}
