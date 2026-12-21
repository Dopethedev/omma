//! _auto_redact
//!
//! Find things worth hiding before anything reads the image.
//!
//! Detection runs on a local OCR pass, using the words and their boxes. Nothing
//! here is clever: a short list of shapes a person would recognise as sensitive,
//! plus the Luhn check that tells a real card number from a random digit run.
//! Every match is reported back, so a caller can see what was hidden and where.

use crate::report::{Bbox, Line, Word};

/// One detected region, in the coordinates of the analyzed image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// What matched: `card`, `email` or `phone`.
    pub label: &'static str,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Padding around a word box, in pixels, so the glyph edges are covered too.
const PAD: u32 = 8;

/// Scan recognized words and lines, and return the boxes to paint out.
///
/// Words are matched individually and across contiguous word spans within each
/// line so spaced card numbers (`4111 1111 1111 1111`) and spaced phone numbers
/// (`+44 20 7946 0958`) are caught without conflating unrelated digits elsewhere
/// on the same line (such as expiry dates) or erasing adjacent columns.
pub fn find(words: &[Word], lines: &[Line], image_width: u32, image_height: u32) -> Vec<Candidate> {
    let mut found: Vec<Candidate> = Vec::new();

    // Group words by their (block, paragraph, line) preserving reading order.
    type LineKey = (u32, u32, u32);
    let mut line_groups: Vec<(LineKey, Vec<&Word>)> = Vec::new();
    for word in words {
        if word.text.trim().is_empty() {
            continue;
        }
        let key = (word.block, word.paragraph, word.line);
        if let Some((_, bucket)) = line_groups.iter_mut().find(|(k, _)| *k == key) {
            bucket.push(word);
        } else {
            line_groups.push((key, vec![word]));
        }
    }

    for (_, group) in &line_groups {
        let n = group.len();
        let mut covered = vec![false; n];

        // 1. Multi-word spans (up to 6 words) — check cards before phones so a
        //    grouped card number is never mislabelled or partially clipped as a
        //    phone number. Prefer longer spans first.
        for target_label in ["card", "phone"] {
            let max_span = n.min(6);
            for span_len in (2..=max_span).rev() {
                let mut start = 0;
                while start + span_len <= n {
                    let end = start + span_len;
                    if covered[start..end].iter().any(|&c| c) {
                        start += 1;
                        continue;
                    }
                    let first_t = group[start].text.trim();
                    let last_t = group[end - 1].text.trim();
                    if !starts_like_number(first_t) || !ends_like_number(last_t) {
                        start += 1;
                        continue;
                    }
                    let joined: String = group[start..end]
                        .iter()
                        .map(|w| w.text.trim())
                        .collect::<Vec<_>>()
                        .join(" ");
                    let matched = match target_label {
                        "card" => classify_card(&joined),
                        _ => classify_phone(&joined),
                    };
                    if matched {
                        let union = union_word_boxes(&group[start..end]);
                        if let Some(candidate) =
                            clip(&union, target_label, image_width, image_height)
                        {
                            push_dedup(&mut found, candidate);
                        }
                        for flag in &mut covered[start..end] {
                            *flag = true;
                        }
                        start = end;
                    } else {
                        start += 1;
                    }
                }
            }
        }

        // 2. Remaining individual words (single-token cards, emails, phones).
        for (idx, word) in group.iter().enumerate() {
            if covered[idx] {
                continue;
            }
            let text = word.text.trim();
            if let Some(label) = classify(text)
                && let Some(candidate) = clip(&word.bbox, label, image_width, image_height)
            {
                push_dedup(&mut found, candidate);
            }
        }
    }

    // 3. Fallback over lines when a caller supplied lines without corresponding
    //    words (e.g., degraded TSV or synthetic tests).
    if words.is_empty() {
        for line in lines {
            let text = line.text.trim();
            if text.is_empty() {
                continue;
            }
            if let Some(label) = classify_line(text)
                && let Some(candidate) = clip(&line.bbox, label, image_width, image_height)
            {
                push_dedup(&mut found, candidate);
            }
        }
    }

    found
}

fn push_dedup(found: &mut Vec<Candidate>, candidate: Candidate) {
    // Only replace existing boxes that actually overlap in BOTH x and y and are
    // fully contained within the new box; never delete unrelated columns on the
    // same horizontal band.
    if found
        .iter()
        .any(|existing| contains_2d(existing, &candidate))
    {
        return;
    }
    found.retain(|existing| !contains_2d(&candidate, existing));
    found.push(candidate);
}

fn contains_2d(outer: &Candidate, inner: &Candidate) -> bool {
    outer.x <= inner.x
        && outer.y <= inner.y
        && outer.x.saturating_add(outer.width) >= inner.x.saturating_add(inner.width)
        && outer.y.saturating_add(outer.height) >= inner.y.saturating_add(inner.height)
}

fn starts_like_number(token: &str) -> bool {
    let trimmed = trim_wrapper(token);
    trimmed
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || c == '+' || c == '(')
        && trimmed.chars().any(|c| c.is_ascii_digit())
}

fn ends_like_number(token: &str) -> bool {
    let trimmed = trim_wrapper(token);
    trimmed
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_digit() || c == ')')
        && trimmed.chars().any(|c| c.is_ascii_digit())
}

fn union_word_boxes(words: &[&Word]) -> Bbox {
    let left = words.iter().map(|w| w.bbox.x).min().unwrap_or(0);
    let top = words.iter().map(|w| w.bbox.y).min().unwrap_or(0);
    let right = words
        .iter()
        .map(|w| w.bbox.x.saturating_add(w.bbox.width))
        .max()
        .unwrap_or(0);
    let bottom = words
        .iter()
        .map(|w| w.bbox.y.saturating_add(w.bbox.height))
        .max()
        .unwrap_or(0);
    Bbox {
        x: left,
        y: top,
        width: right.saturating_sub(left),
        height: bottom.saturating_sub(top),
        normalized: crate::report::Norm {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        },
    }
}

fn clip(bbox: &Bbox, label: &'static str, width: u32, height: u32) -> Option<Candidate> {
    let x = bbox.x.saturating_sub(PAD);
    let y = bbox.y.saturating_sub(PAD);
    let right = bbox
        .x
        .saturating_add(bbox.width)
        .saturating_add(PAD)
        .min(width);
    let bottom = bbox
        .y
        .saturating_add(bbox.height)
        .saturating_add(PAD)
        .min(height);
    if right <= x || bottom <= y {
        return None;
    }
    Some(Candidate {
        label,
        x,
        y,
        width: right - x,
        height: bottom - y,
    })
}

/// Match a whole line when word boxes are unavailable.
fn classify_line(text: &str) -> Option<&'static str> {
    for run in numeric_runs(text) {
        if classify_card(run) {
            return Some("card");
        }
    }
    if text.split_whitespace().any(|w| is_email(trim_wrapper(w))) {
        return Some("email");
    }
    for run in numeric_runs(text) {
        if classify_phone(run) {
            return Some("phone");
        }
    }
    None
}

/// Extract contiguous substrings made of digits and phone/card separators.
fn numeric_runs(text: &str) -> Vec<&str> {
    let mut runs = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        let allowed = ch.is_ascii_digit() || matches!(ch, ' ' | '-' | '(' | ')' | '+' | '.');
        if allowed {
            if start.is_none() && (ch.is_ascii_digit() || ch == '+' || ch == '(') {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            let slice = text[s..idx].trim();
            if !slice.is_empty() {
                runs.push(slice);
            }
        }
    }
    if let Some(s) = start {
        let slice = text[s..].trim();
        if !slice.is_empty() {
            runs.push(slice);
        }
    }
    runs
}

fn trim_wrapper(text: &str) -> &str {
    text.trim_matches(|c: char| {
        matches!(
            c,
            '<' | '>'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | ','
                | '.'
                | ';'
                | ':'
                | '\''
                | '"'
                | '!'
                | '?'
        )
    })
}

fn classify_card(text: &str) -> bool {
    let trimmed = trim_wrapper(text);
    let digits: String = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();
    let digit_ratio = digits.len() as f32 / trimmed.chars().count().max(1) as f32;
    (13..=19).contains(&digits.len()) && digit_ratio > 0.7 && luhn(&digits)
}

fn classify_phone(text: &str) -> bool {
    let trimmed = text.trim_matches(|c: char| {
        matches!(
            c,
            '<' | '>' | '[' | ']' | '{' | '}' | ',' | '.' | ';' | ':' | '\'' | '"' | '!' | '?'
        )
    });
    let digits: String = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();
    let digit_ratio = digits.len() as f32 / trimmed.chars().count().max(1) as f32;
    is_phone(trimmed, &digits, digit_ratio)
}

fn classify(text: &str) -> Option<&'static str> {
    // A card number: 13 to 19 digits that pass Luhn. Checked first, because a
    // grouped card number also looks like a phone number.
    if classify_card(text) {
        return Some("card");
    }
    if is_email(trim_wrapper(text)) {
        return Some("email");
    }
    if classify_phone(text) {
        return Some("phone");
    }
    None
}

fn is_email(text: &str) -> bool {
    let mut parts = text.split('@');
    let (Some(local), Some(domain)) = (parts.next(), parts.next()) else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

fn is_phone(text: &str, digits: &str, digit_ratio: f32) -> bool {
    if digits.len() < 9 || digits.len() > 15 || digit_ratio < 0.6 {
        return false;
    }
    // Require a phone shape rather than any long number: a leading plus, or
    // separators between groups.
    let grouped = text.contains('-') || text.contains(' ') || text.contains('(');
    text.starts_with('+') || grouped
}

fn luhn(digits: &str) -> bool {
    let mut sum = 0u32;
    let mut double = false;
    for ch in digits.chars().rev() {
        let Some(d) = ch.to_digit(10) else {
            return false;
        };
        let mut value = d;
        if double {
            value *= 2;
            if value > 9 {
                value -= 9;
            }
        }
        sum += value;
        double = !double;
    }
    sum.is_multiple_of(10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{Bbox, Norm};

    fn word(text: &str) -> Word {
        Word {
            text: text.to_string(),
            confidence: 90.0,
            bbox: Bbox {
                x: 10,
                y: 20,
                width: 100,
                height: 20,
                normalized: Norm {
                    x: 0.0,
                    y: 0.0,
                    width: 0.0,
                    height: 0.0,
                },
            },
            block: 0,
            paragraph: 0,
            line: 0,
        }
    }

    #[test]
    fn a_real_card_number_is_detected_and_a_random_run_is_not() {
        // 4111 1111 1111 1111 passes Luhn; 1234 5678 9012 3456 does not.
        assert_eq!(classify("4111 1111 1111 1111"), Some("card"));
        assert_eq!(classify("4111111111111111"), Some("card"));
        assert_eq!(classify("1234 5678 9012 3456"), None);
    }

    #[test]
    fn email_addresses_are_detected() {
        assert_eq!(classify("jane@example.com"), Some("email"));
        assert_eq!(classify("not-an-email@"), None);
        assert_eq!(classify("plainword"), None);
    }

    #[test]
    fn phone_numbers_need_a_phone_shape() {
        assert_eq!(classify("+44 20 7946 0958"), Some("phone"));
        assert_eq!(classify("555-0100-234"), Some("phone"));
        assert_eq!(classify("447188200193"), None);
    }

    #[test]
    fn boxes_are_padded_and_clamped_to_the_frame() {
        let found = find(&[word("jane@example.com")], &[], 1000, 1000);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].x, 2);
        assert_eq!(found[0].y, 12);
        assert_eq!(found[0].width, 116);
        assert_eq!(found[0].height, 36);

        // A box at the edge is clipped rather than running past it.
        let edge = find(&[word("jane@example.com")], &[], 40, 40);
        assert_eq!(edge[0].width, 40 - 2);
        assert_eq!(edge[0].height, 40 - 12);
    }

    fn word_at(text: &str, x: u32, y: u32, width: u32, block: u32, line: u32) -> Word {
        Word {
            text: text.to_string(),
            confidence: 92.0,
            bbox: Bbox {
                x,
                y,
                width,
                height: 20,
                normalized: Norm {
                    x: 0.0,
                    y: 0.0,
                    width: 0.0,
                    height: 0.0,
                },
            },
            block,
            paragraph: 1,
            line,
        }
    }

    #[test]
    fn spaced_phone_numbers_split_across_words_are_detected() {
        let words = vec![
            word_at("Call", 10, 20, 40, 1, 1),
            word_at("+44", 60, 20, 30, 1, 1),
            word_at("20", 95, 20, 20, 1, 1),
            word_at("7946", 120, 20, 40, 1, 1),
            word_at("0958", 165, 20, 40, 1, 1),
        ];
        let found = find(&words, &[], 500, 100);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label, "phone");
        assert_eq!(found[0].x, 60 - PAD);
        assert_eq!(found[0].x + found[0].width, 165 + 40 + PAD);
    }

    #[test]
    fn card_number_next_to_expiry_date_on_same_line_is_detected() {
        let words = vec![
            word_at("Card:", 10, 20, 40, 1, 1),
            word_at("4111", 60, 20, 40, 1, 1),
            word_at("1111", 105, 20, 40, 1, 1),
            word_at("1111", 150, 20, 40, 1, 1),
            word_at("1111", 195, 20, 40, 1, 1),
            word_at("Exp", 250, 20, 30, 1, 1),
            word_at("12/28", 285, 20, 40, 1, 1),
        ];
        let found = find(&words, &[], 500, 100);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label, "card");
        assert!(found[0].x >= 50 && found[0].x + found[0].width <= 245);
    }

    #[test]
    fn emails_with_punctuation_or_angle_brackets_are_detected() {
        for raw in [
            "<jane@example.com>",
            "jane@example.com,",
            "jane@example.com.",
            "(jane@example.com)",
        ] {
            assert_eq!(classify(raw), Some("email"), "{raw} should match email");
        }
    }

    #[test]
    fn two_columns_on_same_row_do_not_erase_each_other() {
        let words = vec![
            word_at("555-0100-234", 10, 50, 110, 1, 1),
            word_at("jane@example.com", 300, 50, 140, 2, 1),
        ];
        let found = find(&words, &[], 600, 120);
        assert_eq!(found.len(), 2, "both columns must stay redacted: {found:?}");
        assert!(found.iter().any(|c| c.label == "phone"));
        assert!(found.iter().any(|c| c.label == "email"));
    }
}
