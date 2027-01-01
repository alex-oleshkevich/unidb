// What a person decides by, written so that two texts that differ do not look alike

use icu_properties::props::{
    CanonicalCombiningClass, DefaultIgnorableCodePoint, GeneralCategory, JoiningType,
    PrependedConcatenationMark,
};
use icu_properties::{CodePointMapData, CodePointSetData};
use unicode_segmentation::UnicodeSegmentation as _;

const ZWNJ: char = '\u{200c}';
const ZWJ: char = '\u{200d}';
// Symbols that are blank by design, which no Unicode property says
const BLANK_SYMBOLS: [char; 2] = ['\u{2800}', '\u{1d159}'];
// A path is no longer than this
const MAX_CHARS: usize = 4096;

enum Piece<'a> {
    Text(&'a str),
    Mark(char),
}

pub fn visible(text: &str) -> String {
    joined(&pieces(text))
}

// The middle goes: a path tells where it is at the start and what it is at the end.
// Never a middle with a mark in it, which is all that may tell two values apart
pub fn short(text: &str, max: usize) -> String {
    let pieces = pieces(text);
    let half = max / 2;
    let is_cut = pieces.len() > max
        && !pieces[half..pieces.len() - half]
            .iter()
            .any(|piece| matches!(piece, Piece::Mark(_)));
    if !is_cut {
        return joined(&pieces);
    }

    format!(
        "{}…{}",
        joined(&pieces[..half]),
        joined(&pieces[pieces.len() - half..])
    )
}

fn joined(pieces: &[Piece]) -> String {
    pieces
        .iter()
        .map(|piece| match piece {
            Piece::Text(text) => (*text).to_string(),
            Piece::Mark(next) => format!("⟨U+{:04X}⟩", u32::from(*next)),
        })
        .collect()
}

// A piece is what is drawn as one: a character, a whole emoji, or the mark of a hidden character
fn pieces(text: &str) -> Vec<Piece<'_>> {
    let end = text
        .char_indices()
        .nth(MAX_CHARS)
        .map_or(text.len(), |(at, _)| at);
    let (text, is_longer) = (&text[..end], end < text.len());
    // A space at an end is not seen
    let first = text.len() - text.trim_start_matches(' ').len();
    let last = text.trim_end_matches(' ').len();

    let mut pieces = Vec::new();
    let mut previous = None;
    // A combining mark without something to stand on is drawn on the words around it
    let mut has_base = false;
    for (at, cluster) in text.grapheme_indices(true) {
        // Only the whole form: a joiner of a shorter one changes nothing on the screen
        if emojis::get(cluster).is_some_and(|emoji| emoji.as_str() == cluster) {
            pieces.push(Piece::Text(cluster));
            previous = cluster.chars().next_back();
            has_base = true;
            continue;
        }

        for (inside, next) in cluster.char_indices() {
            let place = at + inside;
            let is_end_space = next == ' ' && (place < first || place >= last);
            let category = CodePointMapData::<GeneralCategory>::new().get(next);
            let is_combining = matches!(
                category,
                GeneralCategory::NonspacingMark
                    | GeneralCategory::SpacingMark
                    | GeneralCategory::EnclosingMark
            );
            let is_joiner = matches!(next, ZWNJ | ZWJ)
                && changes_letters(next, &text[..place], &text[place + next.len_utf8()..]);
            let is_hidden = !is_joiner
                && (is_end_space
                    || is_unseen(next, category)
                    || (is_combining && !has_base)
                    // The second of two equal marks is drawn over the first
                    || (category == GeneralCategory::NonspacingMark && previous == Some(next)));

            if is_hidden {
                pieces.push(Piece::Mark(next));
                has_base = false;
            } else {
                pieces.push(Piece::Text(&text[place..place + next.len_utf8()]));
                if !is_joiner && !is_combining {
                    has_base = next != ' ';
                }
            }
            previous = Some(next);
        }
    }
    if is_longer {
        pieces.push(Piece::Text("…"));
    }

    pieces
}

fn is_unseen(next: char, category: GeneralCategory) -> bool {
    // The mark is written with these, so a text can not spell one out
    next == '⟨'
        || BLANK_SYMBOLS.contains(&next)
        || CodePointSetData::new::<DefaultIgnorableCodePoint>().contains(next)
        || match category {
            GeneralCategory::Control
            | GeneralCategory::PrivateUse
            | GeneralCategory::Unassigned
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator => true,
            // Some format characters of Arabic and other scripts are drawn
            GeneralCategory::Format => {
                !CodePointSetData::new::<PrependedConcatenationMark>().contains(next)
            }
            GeneralCategory::SpaceSeparator => next != ' ',
            _ => false,
        }
}

// A joiner that shapes the letters beside it, by the rules of RFC 5892, appendix A
fn changes_letters(joiner: char, before: &str, after: &str) -> bool {
    let classes = CodePointMapData::<CanonicalCombiningClass>::new();
    let is_after_virama = before
        .chars()
        .next_back()
        .is_some_and(|last| classes.get(last) == CanonicalCombiningClass::Virama);
    if joiner == ZWJ {
        return is_after_virama;
    }
    // At the end of a word the virama looks the same with it and without
    if is_after_virama {
        return after.chars().next().is_some_and(char::is_alphabetic);
    }

    let types = CodePointMapData::<JoiningType>::new();
    let joining = |next: &char| types.get(*next) != JoiningType::Transparent;
    let left = before
        .chars()
        .rev()
        .find(joining)
        .map(|next| types.get(next));
    let right = after.chars().find(joining).map(|next| types.get(next));

    matches!(
        left,
        Some(JoiningType::DualJoining | JoiningType::LeftJoining)
    ) && matches!(
        right,
        Some(JoiningType::DualJoining | JoiningType::RightJoining)
    )
}
