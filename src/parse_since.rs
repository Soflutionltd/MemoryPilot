/// `since` as a moment: a date, an RFC 3339 date and time, or an age
/// (`90m`, `6h`, `2d`, `1w`) counted back from `now`.
fn parse_since(raw: &str, now: chrono::DateTime<chrono::Utc>) -> std::result::Result<chrono::DateTime<chrono::Utc>, String> {
    let raw = raw.trim();
    if let Ok(moment) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Ok(moment.with_timezone(&chrono::Utc));
    }
    if let Ok(day) = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Ok(day.and_time(chrono::NaiveTime::MIN).and_utc());
    }
    let age = raw.char_indices().last().and_then(|(at, unit)| {
        let count: i64 = raw[..at].trim().parse().ok().filter(|count| (1..=100_000).contains(count))?;
        match unit {
            'm' => Some(chrono::Duration::minutes(count)),
            'h' => Some(chrono::Duration::hours(count)),
            'd' => Some(chrono::Duration::days(count)),
            'w' => Some(chrono::Duration::weeks(count)),
            _ => None,
        }
    });
    age.map(|age| now - age)
        .ok_or_else(|| format!("since '{}' is not a date (2026-12-01), a date and time (RFC 3339) or an age (90m, 6h, 2d, 1w)", raw))
}
