//! Invisible-character rules shared by names and notes.
//!
//! Context-dependent invisibles (ZWJ, ZWNJ, variation selectors, tags) are allowed only
//! where the grapheme's base needs them: in emoji, or joiners in scripts other than
//! Latin, Greek and Cyrillic, where they could otherwise forge look-alike names.

/// ZERO WIDTH JOINER.
const ZWJ: char = '\u{200D}';
/// ZERO WIDTH NON-JOINER.
const ZWNJ: char = '\u{200C}';
/// COMBINING ENCLOSING KEYCAP.
const KEYCAP: char = '\u{20E3}';
/// WAVING BLACK FLAG, the base of emoji flag tag sequences.
const BLACK_FLAG: char = '\u{1F3F4}';
/// CANCEL TAG, the terminator of a tag sequence.
const CANCEL_TAG: char = '\u{E007F}';

/// Invisible characters that are never allowed, whatever the context.
///
/// Line and paragraph separators are not included: callers handle them as line breaks.
pub fn is_always_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'
            | '\u{200E}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0D}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFFB}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E001F}'
            | '\u{E0080}'..='\u{E00FF}'
            | '\u{E01F0}'..='\u{E0FFF}'
    )
}

/// Invisible characters that are allowed only in some grapheme clusters.
fn is_context_invisible(c: char) -> bool {
    matches!(
        c,
        ZWJ | ZWNJ | '\u{FE0E}' | '\u{FE0F}' | '\u{E0020}'..='\u{E007F}' | '\u{E0100}'..='\u{E01EF}'
    )
}

/// Whether grapheme `g` has an invisible character its base does not justify.
pub fn grapheme_has_hidden(g: &str) -> bool {
    let mut chars = g.chars();
    let Some(base) = chars.next() else {
        return false;
    };
    if is_always_invisible(base) || is_context_invisible(base) {
        return true;
    }
    let pictographic = is_extended_pictographic(base);
    let joiners = uses_joiners(base);
    let keycap = matches!(base, '0'..='9' | '#' | '*') && g.contains(KEYCAP);
    let flag_tags = base == BLACK_FLAG && g.ends_with(CANCEL_TAG);
    chars.any(|c| {
        if is_always_invisible(c) {
            return true;
        }
        match c {
            ZWJ => !(pictographic || joiners),
            ZWNJ => !joiners,
            '\u{FE0E}' | '\u{FE0F}' => !(pictographic || keycap),
            '\u{E0020}'..='\u{E007F}' => !flag_tags,
            '\u{E0100}'..='\u{E01EF}' => !is_cjk_ideograph(base),
            _ => false,
        }
    })
}

/// A letter of a script where ZWJ/ZWNJ carry meaning: any letter outside
/// Latin, Greek and Cyrillic.
fn uses_joiners(c: char) -> bool {
    c.is_alphabetic() && !is_latin_greek_cyrillic(c)
}

fn is_latin_greek_cyrillic(c: char) -> bool {
    matches!(
        c,
        '\u{0000}'..='\u{02AF}'
            | '\u{0370}'..='\u{052F}'
            | '\u{1C80}'..='\u{1C8F}'
            | '\u{1D00}'..='\u{1DBF}'
            | '\u{1E00}'..='\u{1FFF}'
            | '\u{2C60}'..='\u{2C7F}'
            | '\u{2DE0}'..='\u{2DFF}'
            | '\u{A640}'..='\u{A69F}'
            | '\u{A720}'..='\u{A7FF}'
            | '\u{AB30}'..='\u{AB6F}'
            | '\u{FB00}'..='\u{FB06}'
            | '\u{FF21}'..='\u{FF5A}'
    )
}

fn is_cjk_ideograph(c: char) -> bool {
    matches!(
        c,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{3FFFF}'
    )
}

/// `Extended_Pictographic` ranges from Unicode emoji-data. Regional indicators and
/// skin tone modifiers are not in the property and are handled separately.
const EXTENDED_PICTOGRAPHIC: &[(u32, u32)] = &[
    (0x00A9, 0x00A9),
    (0x00AE, 0x00AE),
    (0x203C, 0x203C),
    (0x2049, 0x2049),
    (0x2122, 0x2122),
    (0x2139, 0x2139),
    (0x2194, 0x2199),
    (0x21A9, 0x21AA),
    (0x231A, 0x231B),
    (0x2328, 0x2328),
    (0x2388, 0x2388),
    (0x23CF, 0x23CF),
    (0x23E9, 0x23F3),
    (0x23F8, 0x23FA),
    (0x24C2, 0x24C2),
    (0x25AA, 0x25AB),
    (0x25B6, 0x25B6),
    (0x25C0, 0x25C0),
    (0x25FB, 0x25FE),
    (0x2600, 0x2605),
    (0x2607, 0x2612),
    (0x2614, 0x2685),
    (0x2690, 0x2705),
    (0x2708, 0x2712),
    (0x2714, 0x2714),
    (0x2716, 0x2716),
    (0x271D, 0x271D),
    (0x2721, 0x2721),
    (0x2728, 0x2728),
    (0x2733, 0x2734),
    (0x2744, 0x2744),
    (0x2747, 0x2747),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2763, 0x2767),
    (0x2795, 0x2797),
    (0x27A1, 0x27A1),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2934, 0x2935),
    (0x2B05, 0x2B07),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x3030, 0x3030),
    (0x303D, 0x303D),
    (0x3297, 0x3297),
    (0x3299, 0x3299),
    (0x1F000, 0x1F0FF),
    (0x1F10D, 0x1F10F),
    (0x1F12F, 0x1F12F),
    (0x1F16C, 0x1F171),
    (0x1F17E, 0x1F17F),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F1AD, 0x1F1E5),
    (0x1F201, 0x1F20F),
    (0x1F21A, 0x1F21A),
    (0x1F22F, 0x1F22F),
    (0x1F232, 0x1F23A),
    (0x1F23C, 0x1F23F),
    (0x1F249, 0x1F3FA),
    (0x1F400, 0x1F53D),
    (0x1F546, 0x1F64F),
    (0x1F680, 0x1F6FF),
    (0x1F774, 0x1F77F),
    (0x1F7D5, 0x1F7FF),
    (0x1F80C, 0x1F80F),
    (0x1F848, 0x1F84F),
    (0x1F85A, 0x1F85F),
    (0x1F888, 0x1F88F),
    (0x1F8AE, 0x1F8FF),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1FAFF),
    (0x1FC00, 0x1FFFD),
];

/// Whether `c` has the Unicode `Extended_Pictographic` property.
pub fn is_extended_pictographic(c: char) -> bool {
    let cp = u32::from(c);
    EXTENDED_PICTOGRAPHIC
        .binary_search_by(|&(lo, hi)| {
            if hi < cp {
                std::cmp::Ordering::Less
            } else if lo > cp {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_pictographic_table_is_sorted() {
        assert!(EXTENDED_PICTOGRAPHIC.windows(2).all(|w| w[0].1 < w[1].0));
        assert!(EXTENDED_PICTOGRAPHIC.iter().all(|&(lo, hi)| lo <= hi));
        assert!(is_extended_pictographic('❤'));
        assert!(is_extended_pictographic('🎂'));
        assert!(!is_extended_pictographic('\u{1F3FB}'));
        assert!(!is_extended_pictographic('\u{1F1F7}'));
        assert!(!is_extended_pictographic('A'));
    }

    #[test]
    fn context_invisible_is_judged_by_base() {
        for fine in [
            "👨\u{200D}",
            "❤\u{FE0F}",
            "1\u{FE0F}\u{20E3}",
            "#\u{FE0F}\u{20E3}",
            "🏴\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}",
            "ی\u{200C}",
            "क\u{200D}",
            "葛\u{E0100}",
            "й",
        ] {
            assert!(!grapheme_has_hidden(fine), "{fine:?}");
        }
        for hidden in [
            "н\u{200D}",
            "e\u{200C}",
            "a\u{FE0F}",
            "1\u{FE0F}",
            "a\u{E0041}",
            "🏴\u{E0067}",
            "a\u{E0100}",
            "\u{200D}",
            "\u{E0041}",
            "\u{3164}",
            "a\u{034F}",
        ] {
            assert!(grapheme_has_hidden(hidden), "{hidden:?}");
        }
    }
}
