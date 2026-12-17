//! A matching date is not evidence that the note concerns the right subject.
use crate::{Result, MONTHS};
use tantivy::{Searcher, Term};

fn names(query: &str) -> impl Iterator<Item = String> + '_ {
    query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .skip(1)
        .filter(|s| {
            s.starts_with(char::is_uppercase)
                && s.chars().count() >= 3
                && s.chars().any(char::is_lowercase)
        })
        .map(str::to_lowercase)
        .filter(|s| !MONTHS.iter().any(|&(en, fr)| s == en || s == fr))
}

pub fn anchors(query: &str, searcher: &Searcher) -> Result<Vec<String>> {
    let field = searcher.schema().get_field("body")?;
    let mut anchors = Vec::new();
    for word in names(query) {
        let frequency = searcher.doc_freq(&Term::from_field_text(field, &word))?;
        // Absent terms may be translated or inflected. Common words are
        // not discriminative enough to impose as constraints.
        if (1..=64).contains(&frequency) {
            anchors.push(word);
        }
    }
    Ok(anchors)
}
pub fn matches(anchors: &[String], words: &[String]) -> bool {
    anchors.is_empty() || anchors.iter().any(|key| words.contains(key))
}
#[cfg(test)]
mod tests {
    #[test]
    fn unrelated_event_on_same_date_is_rejected() {
        let names = super::names("Where was Oriole on March 2, 2025?").collect::<Vec<_>>();
        assert_eq!(names, ["oriole"]);
        assert!(!super::matches(
            &names,
            &crate::terms("March 2, 2025, arrival of Fern.")
        ));
        assert!(super::matches(
            &names,
            &crate::terms("Oriole arrived on March 2, 2025.")
        ));
        assert!(super::matches(&[], &crate::terms("No named restriction.")));
    }
}
