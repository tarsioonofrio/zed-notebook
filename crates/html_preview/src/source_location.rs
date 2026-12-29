//! Finds where in an HTML file the text selected in its rendered page came from. The page keeps
//! no record of that, so the text is searched for among what the markup shows.

use std::ops::{Range, RangeInclusive};

/// How much of each end of a selection is searched for, at most and at least, when it cannot be
/// found whole, as when a script wrote part of it.
const ANCHOR_CHARACTERS: std::ops::RangeInclusive<usize> = 8..=30;

/// Text without whitespace, which differs between a file and its rendering, that remembers the
/// bytes of the file each of its bytes came from.
struct Text {
    characters: String,
    origins: Vec<Range<usize>>,
}

impl Text {
    fn new() -> Self {
        Self {
            characters: String::new(),
            origins: Vec::new(),
        }
    }

    fn push(&mut self, character: char, origin: Range<usize>) {
        if character.is_whitespace() {
            return;
        }
        self.characters.push(character);
        self.origins
            .resize(self.characters.len(), origin.start..origin.end);
    }

    fn markup(source: &str) -> Self {
        let mut text = Self::new();
        for (offset, character) in source.char_indices() {
            text.push(character, offset..offset + character.len_utf8());
        }
        text
    }

    fn shown(source: &str) -> Self {
        let mut text = Self::new();
        let mut offset = 0;
        while let Some(rest) = source.get(offset..)
            && let Some(character) = rest.chars().next()
        {
            if let Some(length) = markup_length(rest) {
                offset += length;
                continue;
            }
            let (character, length) = if character == '&'
                && let Some(entity) = entity(rest)
            {
                entity
            } else {
                (character, character.len_utf8())
            };
            text.push(character, offset..offset + length);
            offset += length;
        }
        text
    }

    /// The match of `needle` whose preceding text agrees the longest with `before`.
    fn find(&self, needle: &str, before: &str) -> Option<usize> {
        self.characters
            .match_indices(needle)
            .map(|(index, _)| {
                let agreement = self.characters.get(..index).map_or(0, |preceding| {
                    preceding
                        .chars()
                        .rev()
                        .zip(before.chars().rev())
                        .take_while(|(left, right)| left == right)
                        .count()
                });
                (index, agreement)
            })
            .reduce(|best, next| if next.1 > best.1 { next } else { best })
            .map(|(index, _)| index)
    }

    fn origin(&self, matched: Range<usize>) -> Option<Range<usize>> {
        let first = self.origins.get(matched.start)?;
        let last = self.origins.get(matched.end.checked_sub(1)?)?;
        Some(first.start..last.end)
    }
}

/// The length of the tag or comment that `rest` starts with, along with the contents of
/// elements that show none of them.
fn markup_length(rest: &str) -> Option<usize> {
    if rest.starts_with("<!--") {
        return Some(rest.find("-->").map_or(rest.len(), |end| end + 3));
    }
    let after = rest.strip_prefix('<')?;
    if !after.starts_with(|next: char| next.is_ascii_alphabetic() || "/!?".contains(next)) {
        return None;
    }
    let mut quote = None;
    let end = rest.char_indices().find_map(|(index, character)| {
        match quote {
            Some(open) if character == open => quote = None,
            Some(_) => {}
            None if character == '"' || character == '\'' => quote = Some(character),
            None if character == '>' => return Some(index + 1),
            None => {}
        }
        None
    });
    let Some(end) = end else {
        return Some(rest.len());
    };
    let name: String = after
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect();
    if name.eq_ignore_ascii_case("script") || name.eq_ignore_ascii_case("style") {
        let closing = format!("</{}", name.to_ascii_lowercase());
        let contents = rest.get(end..)?.to_ascii_lowercase();
        return Some(end + contents.find(&closing).unwrap_or(contents.len()));
    }
    Some(end)
}

/// The character an entity at the start of `rest` stands for, and the entity's length.
fn entity(rest: &str) -> Option<(char, usize)> {
    let end = rest.bytes().take(12).position(|byte| byte == b';')?;
    let name = rest.get(1..end)?;
    let character = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "copy" => '©',
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hexadecimal) => u32::from_str_radix(hexadecimal, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code)?
        }
    };
    Some((character, end + 1))
}

fn locate_in(text: &Text, needle: &str, before: &str) -> Option<Range<usize>> {
    if let Some(start) = text.find(needle, before) {
        return text.origin(start..start + needle.len());
    }
    let boundaries = needle
        .char_indices()
        .map(|(index, _)| index)
        .chain([needle.len()])
        .collect::<Vec<_>>();
    let characters = boundaries.len() - 1;
    let lengths = || (*ANCHOR_CHARACTERS.start()..=characters.min(*ANCHOR_CHARACTERS.end())).rev();
    // The longest end that is in the file, since either may run into the text that is not.
    let start = lengths().find_map(|length| {
        let head = needle.get(..*boundaries.get(length)?)?;
        text.find(head, before)
    })?;
    let rest = text.characters.get(start..)?;
    let end = lengths().find_map(|length| {
        let tail = needle.get(*boundaries.get(characters - length)?..)?;
        Some(start + rest.find(tail)? + tail.len())
    })?;
    text.origin(start..end)
}

/// The lines of `source`, counted from zero, that show `selected`, given the text the page
/// shows `before` it.
pub fn locate(source: &str, before: &str, selected: &str) -> Option<RangeInclusive<u32>> {
    let strip = |text: &str| -> String { text.split_whitespace().collect() };
    let needle = strip(selected);
    if needle.is_empty() {
        return None;
    }
    let before = strip(before);
    // Text that a script writes may still be spelled out in the file.
    let range = locate_in(&Text::shown(source), &needle, &before)
        .or_else(|| locate_in(&Text::markup(source), &needle, &before))?;
    let line = |offset: usize| {
        let newlines = source
            .bytes()
            .take(offset)
            .filter(|byte| *byte == b'\n')
            .count();
        u32::try_from(newlines).ok()
    };
    Some(line(range.start)?..=line(range.end.checked_sub(1)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<!doctype html>
<title>Test</title>
<style>p::after { content: "repeated" }</style>
<body>
<h1>First &amp; <em>only</em>
  heading</h1>
<!-- repeated -->
<p data-note="a > repeated">repeated</p>
<p>between</p>
<p>repeated</p>
<script>document.write("written by a script")</script>
"#;

    #[test]
    fn finds_text_across_tags_entities_and_lines() {
        assert_eq!(locate(PAGE, "", "First & only heading"), Some(4..=5));
        assert_eq!(locate(PAGE, "", "only\nheading"), Some(4..=5));
    }

    #[test]
    fn tells_repeated_text_apart_by_what_precedes_it() {
        assert_eq!(
            locate(PAGE, "First & only heading\n", "repeated"),
            Some(7..=7)
        );
        assert_eq!(locate(PAGE, "repeated\nbetween\n", "repeated"), Some(9..=9));
    }

    #[test]
    fn falls_back_to_the_markup_for_text_from_scripts() {
        assert_eq!(locate(PAGE, "", "written by a script"), Some(10..=10));
        assert_eq!(locate(PAGE, "", "computed elsewhere"), None);
        assert_eq!(locate(PAGE, "", "  "), None);
    }

    #[test]
    fn finds_the_ends_of_a_selection_with_generated_text_inside() {
        let page = "<p>a paragraph that starts in the file</p>\n<p id=x></p>\n<p>and a paragraph that ends in the file</p>";
        let selected =
            "a paragraph that starts in the file\nGENERATED\nand a paragraph that ends in the file";
        assert_eq!(locate(page, "", selected), Some(0..=2));
    }
}
