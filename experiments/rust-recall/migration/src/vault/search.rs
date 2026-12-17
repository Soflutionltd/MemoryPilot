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

/// Cache exactly one authorized view. Every lookup validates all visible IDs
/// and revisions so unrelated journal writes do not evict unchanged rankings.
#[derive(Default)]
pub struct SearchCache {
    active: Option<Snapshot>,
}
struct Snapshot {
    instance: std::sync::Arc<()>,
    app: String,
    keys: Vec<(String, u64)>,
    index: rust_recall_lab::SearchIndex,
    recent: std::collections::VecDeque<([u8; 32], rust_recall_lab::RankedEvidence)>,
}
impl Session<'_> {
    fn rebuild(
        &self,
        cache: &mut SearchCache,
        engine: &VerifiedEngine,
        docs: &[&Memory],
    ) -> Result<()> {
        if docs.is_empty() {
            cache.active = None;
            return Ok(());
        }
        // Records are ordered by ID. Only reuse a missing vector when the
        // live vault, peer, model and revision are all unchanged.
        let previous = cache.active.take().filter(|s| {
            std::sync::Arc::ptr_eq(&s.instance, &self.vault.instance)
                && s.app == self.app
                && s.index.built_by(engine)
        });
        let index = engine.index_quantized(docs.iter().map(|m| {
            let vector = self
                .vault
                .state
                .vectors
                .get(&m.id)
                .map(Vec::as_slice)
                .or_else(|| {
                    let s = previous.as_ref()?;
                    let row = s.keys.binary_search_by(|(id, _)| id.cmp(&m.id)).ok()?;
                    if s.keys[row].1 != m.revision {
                        return None;
                    }
                    s.index.quantized_row(row)
                });
            (m.content.as_str(), vector)
        }))?;
        cache.active = Some(Snapshot {
            instance: self.vault.instance.clone(),
            app: self.app.clone(),
            keys: docs.iter().map(|m| (m.id.clone(), m.revision)).collect(),
            index,
            recent: Default::default(),
        });
        Ok(())
    }
    pub(super) fn repair_index(
        &self,
        cache: &mut SearchCache,
        engine: &VerifiedEngine,
    ) -> Result<serde_json::Value> {
        let docs = self
            .list(false)
            .filter(|m| m.reliable())
            .collect::<Vec<_>>();
        cache.active = None;
        self.rebuild(cache, engine, &docs)?;
        Ok(
            serde_json::json!({"indexed":docs.len(),"projects":docs.iter().map(|m|&m.scope).collect::<BTreeSet<_>>().len()}),
        )
    }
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
        if !cache.active.as_ref().is_some_and(|s| {
            std::sync::Arc::ptr_eq(&s.instance, &self.vault.instance)
                && s.index.built_by(engine)
                && s.app == self.app
                && s.keys.len() == docs.len()
                && s.keys
                    .iter()
                    .zip(&docs)
                    .all(|((id, r), m)| id == &m.id && *r == m.revision)
        }) {
            self.rebuild(cache, engine, &docs)?;
        }
        let snapshot = cache.active.as_mut().ok_or("Missing index")?;
        let key: [u8; 32] = Sha256::digest(query.as_bytes()).into();
        let ranked = if let Some((_, hit)) = snapshot.recent.iter().find(|(k, _)| *k == key) {
            hit.clone()
        } else {
            let hit = engine.search_index(&snapshot.index, query)?;
            if snapshot.recent.len() >= 16 {
                snapshot.recent.pop_front();
            }
            snapshot.recent.push_back((key, hit.clone()));
            hit
        };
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
        vault.connect("other")?;
        let mut session = vault.session("owner", "agent", &key)?;
        assert_eq!(
            session.search(&mut cache, &engine, question, None, None, 5)?,
            ranked
        );
        assert_eq!(
            cache.active.as_ref().ok_or("Missing cache")?.recent.len(),
            1
        );
        let another = session.add(scope.clone(), "fact", &cases[1][0])?;
        let expanded = session.search(&mut cache, &engine, question, None, None, 5)?;
        assert_eq!(expanded["eligible"], 2);
        assert_eq!(expanded["passage"], ranked["passage"]);
        session.change(&another, 1, Change::Archive)?;
        assert_eq!(
            session.search(&mut cache, &engine, question, None, None, 5)?,
            ranked
        );
        assert_eq!(session.repair_index(&mut cache, &engine)?["indexed"], 1);
        assert!(cache.active.as_ref().is_some_and(|s| s.recent.is_empty()));
        session.change(&id, 1, Change::Archive)?;
        assert_eq!(session.repair_index(&mut cache, &engine)?["indexed"], 0);
        assert!(cache.active.is_none());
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
        assert_eq!(
            session.search(&mut cache, &engine, question, None, None, 5)?["passage"]["revision"],
            3
        );
        vault.grant("agent", scope, None)?;
        assert_eq!(
            vault
                .session("owner", "agent", &key)?
                .search(&mut cache, &engine, question, None, None, 5)?["eligible"],
            0
        );
        assert!(cache.active.is_none());
        assert!(vault
            .session("owner", "agent", &key)?
            .verify_window(&engine, question, &[(&id, 3)])?
            .is_none());
        Ok(())
    }
}
