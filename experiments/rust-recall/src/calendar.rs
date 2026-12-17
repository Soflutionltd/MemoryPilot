//! Treat an unambiguous ISO day as an exact constraint, unless a range is requested.
pub fn exact_day<'a>(query: &'a str, tokens: &[String]) -> Option<&'a str> {
    if tokens.iter().any(|token| {
        matches!(
            token.as_str(),
            "before"
                | "after"
                | "until"
                | "since"
                | "between"
                | "avant"
                | "après"
                | "depuis"
                | "entre"
        )
    }) {
        return None;
    }
    let mut dates = query
        .split(|c: char| !c.is_ascii_digit() && c != '-')
        .filter(|text| {
            let b = text.as_bytes();
            if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
                return false;
            }
            let (Ok(year), Ok(month), Ok(day)) = (
                text[..4].parse::<u32>(),
                text[5..7].parse::<u32>(),
                text[8..].parse::<u32>(),
            ) else {
                return false;
            };
            let days = match month {
                2 if year % 400 == 0 || (year % 4 == 0 && year % 100 != 0) => 29,
                2 => 28,
                4 | 6 | 9 | 11 => 30,
                1..=12 => 31,
                _ => return false,
            };
            (1..=days).contains(&day)
        });
    let day = dates.next()?;
    dates.next().is_none().then_some(day)
}

#[cfg(test)]
mod tests {
    #[test]
    fn exact_iso_day_excludes_ranges() {
        let day = |text| super::exact_day(text, &crate::terms(text));
        assert_eq!(day("rapport du 2024-02-29 ?"), Some("2024-02-29"));
        assert_eq!(day("before 2024-02-29"), None);
        assert_eq!(day("2024-02-29 or 2024-03-01"), None);
        assert_eq!(day("2023-02-29"), None);
    }
}
