//! Recheck authorization before inference, even for cached search windows.
use super::*;
use rust_recall_lab::VerifiedEngine;

#[derive(Serialize)]
pub struct Passage<'a> {
    pub id: &'a str,
    pub revision: u64,
    pub text: &'a str,
}
impl Session<'_> {
    pub fn verify_window<'a>(
        &'a self,
        engine: &VerifiedEngine,
        query: &str,
        ids: &[(&str, u64)],
    ) -> Result<Option<Passage<'a>>> {
        if ids.len() > 10 || query.trim().is_empty() || query.len() > 4096 {
            return Err("Invalid search window".into());
        }
        let mut seen = BTreeSet::new();
        let docs = ids
            .iter()
            .filter_map(|&(id, revision)| {
                self.get(id)
                    .filter(|m| m.revision == revision && m.reliable() && seen.insert(id))
            })
            .collect::<Vec<_>>();
        let window = docs
            .iter()
            .map(|m| (m.content.as_str(), None))
            .collect::<Vec<_>>();
        let Some(hit) = engine.verify(query, &window)? else {
            return Ok(None);
        };
        let m = docs.get(hit.index).ok_or("Invalid selection")?;
        if self.get(&m.id).is_none() {
            return Ok(None);
        }
        let text = m
            .content
            .get(hit.start..hit.end)
            .ok_or("Invalid evidence")?;
        Ok(Some(Passage {
            id: &m.id,
            revision: m.revision,
            text,
        }))
    }
}

/// Only a single authorization snapshot is retained. The encrypted journal
/// head invalidates writes, while the ID check catches expirations.
#[derive(Default)]
pub struct SearchCache {
    active: Option<Snapshot>,
}
struct Snapshot {
    head: [u8; 32],
    app: String,
    keys: Vec<(String, u64)>,
    index: rust_recall_lab::SearchIndex,
}
impl Session<'_> {
    pub fn search(
        &self,
        cache: &mut SearchCache,
        engine: &VerifiedEngine,
        query: &str,
        project: Option<&Scope>,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<serde_json::Value> {
        use serde_json::json;
        if !(1..=100).contains(&limit) || query.trim().is_empty() || query.len() > 4096 {
            return Err("Invalid request".into());
        }
        let docs = self
            .list(false)
            .filter(|m| {
                m.reliable()
                    && project.is_none_or(|s| s == &m.scope)
                    && kind.is_none_or(|k| k == m.kind)
            })
            .collect::<Vec<_>>();
        let mut body = json!({"results":[],"confidence":{"abstain":true},"eligible":docs.len()});
        if docs.is_empty() {
            cache.active = None;
            return Ok(body);
        }
        let head = self.vault.head.1;
        if !cache.active.as_ref().is_some_and(|s| {
            s.head == head
                && s.app == self.app
                && s.keys.len() == docs.len()
                && s.keys
                    .iter()
                    .zip(&docs)
                    .all(|((id, r), m)| id == &m.id && *r == m.revision)
        }) {
            cache.active = None;
            let index = engine.index_quantized(docs.iter().map(|m| {
                (
                    m.content.as_str(),
                    self.vault.state.vectors.get(&m.id).map(Vec::as_slice),
                )
            }))?;
            cache.active = Some(Snapshot {
                head,
                app: self.app.clone(),
                keys: docs.iter().map(|m| (m.id.clone(), m.revision)).collect(),
                index,
            });
        }
        let snapshot = cache.active.as_ref().ok_or("Missing index")?;
        let ranked = engine.search_index(&snapshot.index, query)?;
        for pos in ranked.positions.into_iter().take(limit) {
            let m = docs.get(pos).ok_or("Unknown rank")?;
            if self.get(&m.id).is_none() {
                return Err("Search expired".into());
            }
            body["results"]
                .as_array_mut()
                .ok_or("Invalid result")?
                .push(json!({"id":m.id,"kind":m.kind,"revision":m.revision,"content":m.content}));
        }
        if let Some(hit) = ranked.passage {
            let m = docs.get(hit.index).ok_or("Missing source")?;
            if self.get(&m.id).is_none() {
                return Err("Evidence expired".into());
            }
            let text = m
                .content
                .get(hit.start..hit.end)
                .ok_or("Invalid evidence")?;
            body["passage"] = json!({"id":m.id,"revision":m.revision,"text":text});
            body["confidence"]["abstain"] = json!(false);
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expired_capabilities_and_obsolete_candidates_never_reach_the_model() -> Result<()> {
        use std::path::Path;
        let engine = VerifiedEngine::open(
            Path::new(&std::env::var("RECALL_JINA_DIR")?),
            Path::new(&std::env::var("RECALL_RANK_TOKENIZER")?),
            Path::new(&std::env::var("RECALL_RANK_WEIGHTS")?),
        )?;
        let path = std::env::temp_dir().join(format!("mp-evidence-{}", std::process::id()));
        let f = File::create_new(&path)?;
        std::fs::remove_file(path)?;
        let base = Transfer::from_file(f, &[5; 32])?;
        base.seal(&[])?;
        let mut vault = Vault::provision(base, "owner")?;
        let key = vault.connect("agent")?;
        let scope = Scope::Project("A".into());
        vault.grant("agent", scope.clone(), Some(true))?;
        vault.grant("agent", Scope::Global, Some(false))?;
        let mut session = vault.session("owner", "agent", &key)?;
        let cases: Vec<[String; 4]> =
            serde_json::from_str(include_str!("../../../fixtures/contrast.json"))?;
        let [content, question, _, answer] = &cases[0];
        let id = session.add(scope.clone(), "fact", content)?;
        let mut cache = SearchCache::default();
        let ranked = session.search(&mut cache, &engine, question, None, None, 5)?;
        assert_eq!(ranked["passage"]["id"], id);
        let hit = session
            .verify_window(&engine, question, &[(&id, 1)])?
            .ok_or("Evidence missing")?;
        assert_eq!(hit.id, id);
        assert!(hit.text.contains(answer));
        session.change(&id, 1, Change::Archive)?;
        assert_eq!(
            session.search(&mut cache, &engine, question, None, None, 5)?["eligible"],
            0
        );
        assert!(session
            .verify_window(&engine, question, &[(&id, 2)])?
            .is_none());
        session.change(&id, 2, Change::Restore)?;
        assert!(session
            .verify_window(&engine, question, &[(&id, 1)])?
            .is_none());
        vault.grant("agent", scope, None)?;
        assert!(vault
            .session("owner", "agent", &key)?
            .verify_window(&engine, question, &[(&id, 3)])?
            .is_none());
        Ok(())
    }
}
