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
        let hit = session
            .verify_window(&engine, question, &[(&id, 1)])?
            .ok_or("Evidence missing")?;
        assert_eq!(hit.id, id);
        assert!(hit.text.contains(answer));
        session.change(&id, 1, Change::Archive)?;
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
