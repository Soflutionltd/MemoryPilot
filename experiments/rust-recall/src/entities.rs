//! A matching date is not evidence that the note concerns the right subject.
use crate::{Result, MONTHS};
use tantivy::{Searcher, Term};

pub(super) fn names(query: &str) -> impl Iterator<Item = String> + '_ {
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
// Use the complete union only for bounded, selective posting lists.
pub fn focused_ids(keys: &[String], searcher: &Searcher) -> Result<Vec<u64>> {
    use tantivy::{collector::TopDocs, query::TermQuery, schema::IndexRecordOption};
    let mut ids = std::collections::BTreeSet::new();
    let field = searcher.schema().get_field("body")?;
    for key in keys {
        let term = Term::from_field_text(field, key);
        let query = TermQuery::new(term, IndexRecordOption::Basic);
        for (_, address) in searcher.search(&query, &TopDocs::with_limit(129).order_by_score())? {
            let col = searcher
                .segment_reader(address.segment_ord)
                .fast_fields()
                .u64("key")?;
            ids.insert(col.first(address.doc_id).ok_or("missing id")?);
            if ids.len() > 128 {
                return Ok(Vec::new());
            }
        }
    }
    Ok(ids.into_iter().collect())
}
pub fn matches(anchors: &[String], words: &[String]) -> bool {
    anchors.is_empty() || anchors.iter().any(|key| words.contains(key))
}
#[cfg(test)]
mod tests {
    #[test]
    fn union_deduplicates_names_and_falls_back_on_overflow() -> crate::Result<()> {
        use tantivy::{
            doc,
            schema::{Schema, FAST, TEXT},
            Index,
        };
        let mut schema = Schema::builder();
        let body = schema.add_text_field("body", TEXT);
        let key = schema.add_u64_field("key", FAST);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 16_000_000)?;
        for id in 1u64..=129 {
            let text = match id {
                1 => "Orion Vega",
                2 => "Vega",
                _ => "Other",
            };
            writer.add_document(doc!(body=>text,key=>id))?;
        }
        writer.commit()?;
        let reader = index.reader()?;
        let searcher = reader.searcher();
        let anchors = super::anchors("Where are Orion and Vega?", &searcher)?;
        assert_eq!(super::focused_ids(&anchors, &searcher)?, [1, 2]);
        assert!(super::focused_ids(&["other".into(), "vega".into()], &searcher)?.is_empty());
        assert!(super::focused_ids(&[], &searcher)?.is_empty());
        Ok(())
    }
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
