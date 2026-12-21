//! 3GPP release letters, labels and PDF release-directory mapping.
//!
//! Spec Butler assigns letters `a..=k` to releases 10..=20. The downloader's
//! PDF tree generalizes the same arithmetic to `Rel-<NN>` directories for
//! `NN` 10..=35 (`a..=z`), and ignores directories below 10.

use std::fmt;

/// Known 3GPP release (Rel-10 through Rel-20), ordered by release number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Release(u8);

impl Release {
    /// First 3GPP release represented by a letter in archive filenames.
    pub const MIN_NUMBER: u8 = 10;

    /// Last 3GPP release represented by a letter in archive filenames.
    pub const MAX_NUMBER: u8 = 20;

    /// Build a release from its archive letter (`a`..=`k`).
    ///
    /// ASCII case is ignored so callers that did not normalize a version code
    /// first still get the release. Letters outside `a..=k` return `None`.
    pub fn from_letter(letter: char) -> Option<Self> {
        let letter = letter.to_ascii_lowercase();
        match letter {
            'a'..='k' => Some(Self(Self::MIN_NUMBER + (letter as u8 - b'a'))),
            _ => None,
        }
    }

    /// Build a release from its number (`10`..=`20`).
    pub fn from_number(number: u8) -> Option<Self> {
        (Self::MIN_NUMBER..=Self::MAX_NUMBER)
            .contains(&number)
            .then_some(Self(number))
    }

    /// Release letter used in archive filenames (`a` for Rel-10, `k` for
    /// Rel-20).
    pub fn letter(self) -> char {
        char::from(b'a' + (self.0 - Self::MIN_NUMBER))
    }

    /// Numeric release (`10`..=`20`).
    pub fn number(self) -> u8 {
        self.0
    }

    /// Human-readable release label such as `Rel-17`.
    pub fn label(self) -> String {
        format!("Rel-{}", self.0)
    }
}

impl fmt::Display for Release {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Rel-{}", self.0)
    }
}

/// Map a PDF release directory number to its major-version letter.
///
/// Mirrors the downloader's `release_letter`: numbers below 10 return `None`
/// and numbers 10..=35 map to `a..=z`. Numbers above 35 also return `None`:
/// the legacy code computes `chr(ord("a") + n - 10)` and rejects results
/// outside `a..=z`.
pub fn release_dir_letter(number: u32) -> Option<char> {
    if (10..=35).contains(&number) {
        char::from_u32(u32::from(b'a') + (number - 10))
    } else {
        None
    }
}

/// Parse the numeric part of a PDF release directory name such as `Rel-20`.
///
/// The legacy regex is `^Rel-(\d+)$` with a case-sensitive uppercase `Rel-`
/// prefix. Leading zeros are accepted as in Python's `int()`; overflow yields
/// `None`.
pub fn parse_release_dir_number(directory: &str) -> Option<u32> {
    let digits = directory.strip_prefix("Rel-")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u32>().ok()
}

/// Map a PDF release directory name (`Rel-14`, `Rel-21`, ...) to its letter.
///
/// Returns `None` for names that do not match `Rel-<digits>`, release numbers
/// below 10 and numbers above 35.
pub fn parse_release_dir_letter(directory: &str) -> Option<char> {
    release_dir_letter(parse_release_dir_number(directory)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_from_letter_and_number_cover_a_to_k() {
        assert_eq!(Release::from_letter('H'), Release::from_letter('h'));
        for (index, letter) in ('a'..='k').enumerate() {
            let number = u8::try_from(index + 10).expect("release number fits in u8");
            let release = Release::from_letter(letter).expect("known letter");
            assert_eq!(release.number(), number);
            assert_eq!(Release::from_number(number), Some(release));
            assert_eq!(release.letter(), letter);
            assert_eq!(release.label(), format!("Rel-{number}"));
            assert_eq!(release.to_string(), format!("Rel-{number}"));
        }
    }

    #[test]
    fn release_rejects_letters_and_numbers_outside_a_to_k() {
        for letter in ('l'..='z')
            .chain('A'..='Z')
            .filter(|c| !('A'..='K').contains(c))
        {
            assert_eq!(Release::from_letter(letter), None);
        }
        for number in [0, 1, 9, 21, 26, 35, 36, 255] {
            assert_eq!(Release::from_number(number), None);
        }
    }

    #[test]
    fn release_orders_by_number() {
        let mut releases: Vec<Release> = ['k', 'a', 'h', 'e']
            .into_iter()
            .map(|letter| Release::from_letter(letter).expect("known letter"))
            .collect();
        releases.sort();
        let numbers: Vec<u8> = releases.iter().map(|release| release.number()).collect();
        assert_eq!(numbers, [10, 14, 17, 20]);
    }

    #[test]
    fn release_dir_letter_maps_ten_to_thirty_five() {
        let cases = [
            (0, None),
            (9, None),
            (10, Some('a')),
            (11, Some('b')),
            (14, Some('e')),
            (17, Some('h')),
            (20, Some('k')),
            (21, Some('l')),
            (26, Some('q')),
            (35, Some('z')),
            (36, None),
            (100, None),
        ];
        for (number, expected) in cases {
            assert_eq!(release_dir_letter(number), expected, "Rel-{number}");
        }
    }

    #[test]
    fn parse_release_dir_requires_uppercase_prefix_and_digits() {
        let cases = [
            ("Rel-10", Some((10, Some('a')))),
            ("Rel-14", Some((14, Some('e')))),
            ("Rel-20", Some((20, Some('k')))),
            ("Rel-21", Some((21, Some('l')))),
            ("Rel-35", Some((35, Some('z')))),
            ("Rel-09", Some((9, None))),
            ("Rel-9", Some((9, None))),
            ("Rel-36", Some((36, None))),
            ("Rel-014", Some((14, Some('e')))),
            ("Rel-100", Some((100, None))),
            ("rel-20", None),
            ("REL-20", None),
            ("Rel-20/", None),
            ("Rel-20x", None),
            ("Rel-", None),
            ("Rel-+20", None),
            ("other", None),
            ("", None),
        ];
        for (directory, expected) in cases {
            assert_eq!(
                parse_release_dir_number(directory),
                expected.map(|(number, _)| number),
                "{directory}"
            );
            assert_eq!(
                parse_release_dir_letter(directory),
                expected.and_then(|(_, letter)| letter),
                "{directory}"
            );
        }
    }
}
