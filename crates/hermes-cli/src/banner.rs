pub const REFORMED_CROSS_WIDTH: u16 = 29;
pub const REFORMED_CROSS_HEIGHT: u16 = 17;
// Composed and validated with ApollinaireASCII.
pub const REFORMED_CROSS: &str = include_str!("reformed_cross.txt");

pub const REFORMED_CROSS_LARGE_WIDTH: u16 = 41;
pub const REFORMED_CROSS_LARGE_HEIGHT: u16 = 25;
// Composed and validated with ApollinaireASCII.
pub const REFORMED_CROSS_LARGE: &str = include_str!("reformed_cross_large.txt");

pub fn reformed_cross_for(width: u16, height: u16) -> Option<(&'static str, u16, u16)> {
    if width >= REFORMED_CROSS_LARGE_WIDTH && height >= REFORMED_CROSS_LARGE_HEIGHT {
        Some((
            REFORMED_CROSS_LARGE,
            REFORMED_CROSS_LARGE_WIDTH,
            REFORMED_CROSS_LARGE_HEIGHT,
        ))
    } else if width >= REFORMED_CROSS_WIDTH && height >= REFORMED_CROSS_HEIGHT {
        Some((REFORMED_CROSS, REFORMED_CROSS_WIDTH, REFORMED_CROSS_HEIGHT))
    } else {
        None
    }
}

pub fn startup_banner() -> &'static str {
    "Reformed Agent"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mirror_char(ch: char) -> char {
        match ch {
            '/' => '\\',
            '\\' => '/',
            '(' => ')',
            ')' => '(',
            '<' => '>',
            '>' => '<',
            '`' => '\'',
            '\'' => '`',
            other => other,
        }
    }

    fn assert_valid_symmetric_cross(art: &str, expected_width: u16, expected_height: u16) {
        let lines: Vec<&str> = art.lines().collect();
        assert_eq!(lines.len(), usize::from(expected_height));
        for line in &lines {
            assert_eq!(line.len(), usize::from(expected_width));
            assert!(line.bytes().all(|b| (0x20..=0x7E).contains(&b)));
            let mirrored: String = line.chars().rev().map(mirror_char).collect();
            assert_eq!(*line, mirrored);
        }
    }

    #[test]
    fn startup_banner_names_reformed_agent() {
        assert_eq!(startup_banner(), "Reformed Agent");
    }

    #[test]
    fn reformed_cross_variants_are_rectangular_printable_and_symmetric() {
        assert_valid_symmetric_cross(REFORMED_CROSS, REFORMED_CROSS_WIDTH, REFORMED_CROSS_HEIGHT);
        assert_valid_symmetric_cross(
            REFORMED_CROSS_LARGE,
            REFORMED_CROSS_LARGE_WIDTH,
            REFORMED_CROSS_LARGE_HEIGHT,
        );
    }

    #[test]
    fn reformed_cross_for_selects_largest_variant_that_fits() {
        assert_eq!(
            reformed_cross_for(41, 25),
            Some((REFORMED_CROSS_LARGE, 41, 25))
        );
        assert_eq!(reformed_cross_for(40, 25), Some((REFORMED_CROSS, 29, 17)));
        assert_eq!(reformed_cross_for(78, 17), Some((REFORMED_CROSS, 29, 17)));
        assert_eq!(reformed_cross_for(29, 17), Some((REFORMED_CROSS, 29, 17)));
        assert_eq!(reformed_cross_for(28, 17), None);
        assert_eq!(reformed_cross_for(29, 16), None);
    }
}
