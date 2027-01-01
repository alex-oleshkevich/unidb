// What a person decides by, written so that two texts that differ do not look alike

use std::collections::HashSet;
use std::ops::Range;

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
    // Most text is plain ASCII, and titles are written on every frame
    let is_plain = text.len() <= MAX_CHARS
        && text.bytes().all(|byte| matches!(byte, b' '..=b'~'))
        && !text.starts_with(' ')
        && !text.ends_with(' ');
    if is_plain {
        return text.to_string();
    }

    joined(&pieces(text, false))
}

// A line of a message, whose indent is its layout
pub fn message_line(line: &str) -> String {
    let line = line.replace('\t', "    ");
    let text = line.trim_end_matches([' ', '\r']);
    let words = text.trim_start_matches(' ');

    format!("{}{}", &text[..text.len() - words.len()], visible(words))
}

// The two values of a thing that changed, which the user tells apart. No joiner and no emoji is
// taken on trust: where a script allows one, the font can still draw nothing for it
pub fn changed(before: &str, after: &str) -> (String, String) {
    // Where a line wraps, a space is not seen either
    let spaceless = |text: &str| text.replace(' ', "");
    let by_spaces = before != after && spaceless(before) == spaceless(after);
    let strict = |text| {
        let shown = joined(&pieces(text, true));
        if by_spaces {
            shown.replace(' ', "⟨U+0020⟩")
        } else {
            shown
        }
    };

    (strict(before), strict(after))
}

// The middle goes: a path tells where it is at the start and what it is at the end.
// Never a middle with a mark in it, which is all that may tell two values apart
pub fn short(text: &str, max: usize) -> String {
    let pieces = pieces(text, false);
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
    let mut shown = String::new();
    for piece in pieces {
        match piece {
            Piece::Text(text) => shown.push_str(text),
            Piece::Mark(next) => shown.push_str(&format!("⟨U+{:04X}⟩", u32::from(*next))),
        }
    }

    shown
}

// A piece is what is drawn as one: a character, a whole emoji, or the mark of a hidden character.
// Of a text that is too long, both ends are read
fn pieces(text: &str, is_strict: bool) -> Vec<Piece<'_>> {
    // A space at an end is not seen
    let first = text.len() - text.trim_start_matches(' ').len();
    let last = text.trim_end_matches(' ').len();
    let edges = (first, last);

    let mut pieces = Vec::new();
    if text.char_indices().nth(MAX_CHARS).is_none() {
        read(text, 0..text.len(), edges, is_strict, &mut pieces);
        return pieces;
    }

    let at = |found: Option<(usize, char)>| found.map_or(0, |(at, _)| at);
    let head = at(text.char_indices().nth(MAX_CHARS / 2));
    let tail = at(text.char_indices().nth_back(MAX_CHARS / 2));
    read(text, 0..head, edges, is_strict, &mut pieces);
    pieces.push(Piece::Text("…"));
    read(text, tail..text.len(), edges, is_strict, &mut pieces);

    pieces
}

fn read<'a>(
    text: &'a str,
    part: Range<usize>,
    (first, last): (usize, usize),
    is_strict: bool,
    pieces: &mut Vec<Piece<'a>>,
) {
    // A combining mark without something to stand on is drawn on the words around it
    let mut has_base = false;
    for (at, cluster) in text[part.clone()].grapheme_indices(true) {
        // Only the whole form: a joiner of a shorter one changes nothing on the screen
        let is_emoji =
            !is_strict && emojis::get(cluster).is_some_and(|emoji| emoji.as_str() == cluster);
        if is_emoji {
            pieces.push(Piece::Text(cluster));
            has_base = true;
            continue;
        }

        // The second of two equal marks on a letter is drawn over the first. A cluster can hold
        // several letters, as a Hindi conjunct does
        let mut marks = HashSet::new();
        for (inside, next) in cluster.char_indices() {
            let place = part.start + at + inside;
            let end = place + next.len_utf8();
            let is_end_space = next == ' ' && (place < first || place >= last);
            let category = CodePointMapData::<GeneralCategory>::new().get(next);
            let is_combining = matches!(
                category,
                GeneralCategory::NonspacingMark
                    | GeneralCategory::SpacingMark
                    | GeneralCategory::EnclosingMark
            );
            let is_stacked = matches!(
                category,
                GeneralCategory::NonspacingMark | GeneralCategory::EnclosingMark
            ) && !marks.insert(next);
            let is_joiner = !is_strict
                && matches!(next, ZWNJ | ZWJ)
                && changes_letters(next, &text[..place], &text[end..]);
            let is_hidden = !is_joiner
                && (is_end_space
                    || is_unseen(next, category)
                    || (is_combining && !has_base)
                    || is_stacked);

            if is_hidden {
                pieces.push(Piece::Mark(next));
                // The marks after a hidden one still stand on the letter before it
                has_base &= is_combining || matches!(next, ZWNJ | ZWJ);
            } else {
                pieces.push(Piece::Text(&text[place..end]));
                if !is_joiner && !is_combining {
                    marks.clear();
                    has_base = next != ' ';
                }
            }
        }
    }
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

// A joiner that shapes the letters beside it, by the rules of RFC 5892, appendix A, and
// ZWJ before a virama, which Bengali writes
fn changes_letters(joiner: char, before: &str, after: &str) -> bool {
    let classes = CodePointMapData::<CanonicalCombiningClass>::new();
    let is_virama = |next: char| classes.get(next) == CanonicalCombiningClass::Virama;
    let is_after_virama = before.chars().next_back().is_some_and(is_virama);
    if joiner == ZWJ {
        let is_before_virama = before.chars().next_back().is_some_and(char::is_alphabetic)
            && after.chars().next().is_some_and(is_virama);
        return is_after_virama || is_before_virama;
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
