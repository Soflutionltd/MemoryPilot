//! Recall, project brain and project context, global prompt.

use super::*;

#[cfg(test)]
#[path = "recall_pin_tests.rs"]
mod pin_tests;

/// Longest memory text on one compact recall line.
const COMPACT_LINE_BYTES: usize = 200;
/// Id prefix shown on a cut line; `get_memory` accepts it.
const SHORT_ID_LEN: usize = 8;
/// A recall announces the memories that expire within this many days.
const EXPIRING_WITHIN_DAYS: i64 = 14;
/// How many of them it lists, most important first.
const MAX_EXPIRING_RECALLED: usize = 5;

/// What a recall was asked.
#[derive(Clone, Copy)]
pub struct RecallRequest<'a> {
    pub project: Option<&'a str>,
    pub working_dir: Option<&'a str>,
    pub hints: Option<&'a str>,
    pub mode: RecallMode,
    pub explain: bool,
    pub compact: bool,
    pub scope: &'a MemoryScope,
}

impl RecallMode {
    /// The store enforces tenant visibility; recall additionally needs the
    /// resolved project. An unresolved project never means "all projects".
    pub fn pinned_for_project(self, store: &impl RecallStore, project: Option<&str>) -> Result<Vec<Memory>, String> {
        let project = Database::canonical_project(project);
        let mut pins = store.pinned_memories()?;
        pins.retain(|memory| Database::should_include_in_context(memory, project.as_deref(), self));
        Ok(pins)
    }
}

impl Database {
    pub(super) fn preview_snippet(content: &str) -> String {
        let trimmed = content.trim().replace('\n', " ");
        if trimmed.len() <= 120 {
            trimmed
        } else {
            format!("{}...", trimmed.chars().take(117).collect::<String>())
        }
    }

    pub(super) fn recall_explanation(
        &self,
        memory: &Memory,
        selection_source: &str,
        project: Option<&str>,
        mode: RecallMode,
        search_score: Option<f64>,
        link_boosts: &std::collections::HashMap<String, f64>,
    ) -> serde_json::Value {
        let graph_boost = link_boosts.get(&memory.id).copied().unwrap_or(0.0);
        serde_json::json!({
            "id": memory.id,
            "kind": memory.kind,
            "project": memory.project,
            "selection_source": selection_source,
            "importance": memory.importance,
            "access_count": memory.access_count,
            "updated_at": memory.updated_at,
            "search_score": search_score,
            "reason": {
                "mode": mode.as_str(),
                "project_match": project.is_some() && memory.project.as_deref() == project,
                "importance_weight": ((memory.importance as f64 / 3.0) * 100.0).round() / 100.0,
                "recency_boost": Self::recency_boost(memory),
                "access_boost": Self::access_boost(memory),
                "graph_boost": (graph_boost * 100.0).round() / 100.0,
                "age_days": Self::memory_age_days(memory),
            }
        })
    }

    // ─── GLOBAL PROMPT (auto-scan) ────────────────────

    pub fn get_global_prompt(
        &self,
        project: Option<&str>,
        working_dir: Option<&str>,
    ) -> Option<String> {
        let canonical_project = Self::canonical_project(project);
        let mut prompts: Vec<String> = Vec::new();

        // Helper to read file if modified since last cache, or use cache
        fn get_cached_prompt(path: &std::path::Path) -> Option<String> {
            if !path.exists() {
                return None;
            }
            let metadata = std::fs::metadata(path).ok()?;
            let modified = metadata.modified().ok()?;

            let mut cache = crate::PROMPT_CACHE.lock().unwrap();
            let path_str = path.to_string_lossy().to_string();

            if let Some((last_mod, content)) = cache.get(&path_str) {
                if last_mod == &modified {
                    return Some(content.clone());
                }
            }

            if let Ok(content) = std::fs::read_to_string(path) {
                cache.insert(path_str, (modified, content.clone()));
                Some(content)
            } else {
                None
            }
        }

        // 1. Check configured path
        if let Some(path_str) = self.get_config("global_prompt_path") {
            let path = std::path::Path::new(&path_str);
            if let Some(content) = get_cached_prompt(path) {
                prompts.push(content);
            }
        }

        // 2. Auto-scan ~/.MemoryPilot/GLOBAL_PROMPT.md
        let home_prompt = crate::layout::path(crate::layout::Area::Config, PROMPT_FILE);
        if let Some(path) = &home_prompt {
            if let Some(content) = get_cached_prompt(path) {
                if !prompts.iter().any(|p| p == &content) {
                    prompts.push(content);
                }
            }
        }

        // 3. Auto-scan project root GLOBAL_PROMPT.md
        let proj_dir: Option<String> = working_dir.map(Self::infer_project_root).or_else(|| {
            let proj_name = canonical_project.as_deref()?;
            self.project_path(proj_name)
        });

        if let Some(dir) = proj_dir {
            let proj_prompt = std::path::Path::new(&dir).join(PROMPT_FILE);
            if let Some(content) = get_cached_prompt(&proj_prompt) {
                if !prompts.iter().any(|p| p == &content) {
                    prompts.push(content);
                }
            }
        }

        if prompts.is_empty() {
            None
        } else {
            Some(prompts.join("\n\n---\n\n"))
        }
    }

    // ─── AAAK-STYLE COMPRESSION ─────────────────────────

    /// What a memory takes of the recall budget: the text the answer
    /// prints, which a compact line cuts at [`COMPACT_LINE_BYTES`].
    fn recall_cost(content: &str, compact: bool) -> usize {
        if compact {
            content.len().min(COMPACT_LINE_BYTES)
        } else {
            content.len()
        }
    }

    /// A skill MemoryPilot extracted from the conversations by itself: a
    /// search finds it, a recall does not put it forward.
    fn is_extracted_skill(memory: &Memory) -> bool {
        memory.kind == "skill" && memory.tags.iter().any(|tag| tag == "auto")
    }

    pub(super) fn compress_memory(mem: &Memory) -> String {
        let kind_short = match mem.kind.as_str() {
            "decision" => "DEC",
            "preference" => "PREF",
            "bug" => "BUG",
            "pattern" => "PAT",
            "skill" => "SKILL",
            "credential" => "CRED",
            "snippet" => "SNIP",
            "todo" => "TODO",
            "note" => "NOTE",
            "fact" => "FACT",
            "transcript" => "TXN",
            "architecture" => "ARCH",
            "milestone" => "MILE",
            "problem" => "PROB",
            "external_request" => "EXT",
            _ => "MEM",
        };
        let truncated = crate::text::preview_words(&mem.content, COMPACT_LINE_BYTES);
        // A cut line names its memory, so the agent can fetch the rest
        // with get_memory.
        let id_str = if mem.content.len() > COMPACT_LINE_BYTES {
            format!(" [id:{}]", crate::text::prefix(&mem.id, SHORT_ID_LEN))
        } else {
            String::new()
        };
        let tags_str = if mem.tags.is_empty() {
            String::new()
        } else {
            format!(" | tags:{}", mem.tags.join(","))
        };
        let proj_str = mem
            .project
            .as_ref()
            .map(|p| format!(" | proj:{}", p))
            .unwrap_or_default();
        // An unconfirmed "this never happened" must not read as a fact.
        let unverified = if unverified::is_unverified(mem) { " unverified" } else { "" };
        format!(
            "[{}:{}{}] {}{}{}{}",
            kind_short,
            mem.importance,
            unverified,
            truncated.replace('\n', " "),
            id_str,
            tags_str,
            proj_str
        )
    }

    pub(super) fn compress_memories(mems: &[Memory]) -> String {
        mems.iter()
            .map(Self::compress_memory)
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) fn compress_strings(kind: &str, items: &[String]) -> String {
        if items.is_empty() {
            return String::new();
        }
        let tag = kind.to_uppercase();
        items
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let truncated = crate::text::preview_words(s, 150);
                format!("[{}:{}] {}", tag, i + 1, truncated.replace('\n', " "))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn get_project_brain(
        &self,
        project: &str,
        max_tokens: Option<usize>,
        compact: bool,
    ) -> Result<serde_json::Value, String> {
        let canonical_project =
            Self::canonical_project_name(project).ok_or("Project name cannot be empty")?;
        let max_t = max_tokens.unwrap_or(1500);
        let max_chars = max_t * 4;
        let mut current_chars = 0;

        let mut tech_stack = Vec::new();
        for tech in self.project_entities(&canonical_project, &["tech"], 15) {
            let len = tech.len();
            if current_chars + len > max_chars { break; }
            current_chars += len;
            tech_stack.push(tech);
        }

        let (core_arch, _) =
            self.list_memories(Some(&canonical_project), Some("architecture"), None, 10, 0)?;
        let mut arch_content = Vec::new();
        for m in core_arch {
            if !Self::should_include_in_context(&m, Some(&canonical_project), RecallMode::Safe) {
                continue;
            }
            if current_chars + m.content.len() > max_chars {
                break;
            }
            current_chars += m.content.len();
            arch_content.push(m.content);
        }

        let (decisions, _) =
            self.list_memories(Some(&canonical_project), Some("decision"), None, 10, 0)?;
        let mut dec_content = Vec::new();
        for m in decisions {
            if !Self::should_include_in_context(&m, Some(&canonical_project), RecallMode::Safe) {
                continue;
            }
            if current_chars + m.content.len() > max_chars {
                break;
            }
            current_chars += m.content.len();
            dec_content.push(m.content);
        }

        let (bugs, _) = self.list_memories(Some(&canonical_project), Some("bug"), None, 10, 0)?;
        let mut bug_content = Vec::new();
        for m in bugs {
            if !Self::should_include_in_context(&m, Some(&canonical_project), RecallMode::Safe) {
                continue;
            }
            let line = match self.verification(&m, false) {
                Some(found) if found["status"] == "likely_resolved" || found["status"] == "possibly_resolved" => {
                    let commit = &found["commits"][0];
                    format!(
                        "[{} by {} {}] {}",
                        found["status"].as_str().unwrap_or_default(),
                        commit["sha"].as_str().unwrap_or_default(),
                        commit["subject"].as_str().unwrap_or_default(),
                        m.content
                    )
                }
                _ => m.content,
            };
            if current_chars + line.len() > max_chars {
                break;
            }
            current_chars += line.len();
            bug_content.push(line);
        }

        let mut recent_content = Vec::new();
        for content in self.recent_project_contents(&canonical_project, 7, 10)? {
            if current_chars + content.len() > max_chars { break; }
            current_chars += content.len();
            recent_content.push(content);
        }

        let mut key_components = Vec::new();
        for comp in self.project_entities(&canonical_project, &["component", "file"], 15) {
            let len = comp.len();
            if current_chars + len > max_chars { break; }
            current_chars += len;
            key_components.push(comp);
        }

        // Team members (person entities)
        let team_members = self.project_entities(&canonical_project, &["person"], 20);

        let derived_facts = self.compact_project_facts(&canonical_project);

        if compact {
            let mut lines = Vec::new();
            lines.push(format!("# {} brain", canonical_project));
            if let Some(facts) = derived_facts.as_ref().and_then(|f| f.as_object()) {
                for (key, value) in facts {
                    let text = match value {
                        serde_json::Value::Array(items) => items
                            .iter()
                            .filter_map(|item| item.as_str())
                            .collect::<Vec<_>>()
                            .join("; "),
                        other => other.as_str().unwrap_or_default().to_string(),
                    };
                    lines.push(format!("REPO {}: {}", key.to_uppercase(), text));
                }
            }
            if !tech_stack.is_empty() {
                lines.push(format!("STACK: {}", tech_stack.join(", ")));
            }
            if !key_components.is_empty() {
                lines.push(format!("COMPONENTS: {}", key_components.join(", ")));
            }
            if !team_members.is_empty() {
                lines.push(format!("TEAM: {}", team_members.join(", ")));
            }
            if !arch_content.is_empty() {
                lines.push(Self::compress_strings("ARCH", &arch_content));
            }
            if !dec_content.is_empty() {
                lines.push(Self::compress_strings("DEC", &dec_content));
            }
            if !bug_content.is_empty() {
                lines.push(Self::compress_strings("BUG", &bug_content));
            }
            if !recent_content.is_empty() {
                lines.push(Self::compress_strings("RECENT", &recent_content));
            }
            return Ok(
                serde_json::json!({ "compact": lines.join("\n"), "approx_tokens_used": lines.join("\n").len() / 4 }),
            );
        }

        let mut brain = serde_json::json!({
            "project": canonical_project,
            "tech_stack": tech_stack,
            "core_architecture": arch_content,
            "current_critical_decisions": dec_content,
            "active_bugs_known": bug_content,
            "recent_changes": recent_content,
            "key_components": key_components,
            "team_members": team_members,
            "approx_tokens_used": current_chars / 4
        });
        if let Some(facts) = derived_facts {
            brain["derived_facts"] = facts;
        }
        Ok(brain)
    }

    /// A known folder contradicting the requested project is ambiguous.
    /// A guessed slug for an unregistered folder is not evidence of a conflict.
    fn context_project(&self, project: Option<&str>, working_dir: Option<&str>) -> Result<Option<String>, String> {
        let named = project.and_then(|name| self.resolve_project(name));
        let detected = working_dir.map(|dir| self.detect_project(dir)).transpose()?.flatten();
        if let (Some(name), Some(folder)) = (&named, &detected) {
            if name != folder && self.project_path(folder).is_some() {
                return Ok(None);
            }
        }
        Ok(named.or(detected))
    }

    pub fn get_project_context(
        &self,
        project: Option<&str>,
        working_dir: Option<&str>,
        mode: RecallMode,
        scope: &MemoryScope,
    ) -> Result<serde_json::Value, String> {
        let proj_name = self.context_project(project, working_dir)?;
        let proj_ref = proj_name.as_deref();
        let (proj_memories, proj_total) = if let Some(p) = proj_ref {
            let (memories, total) =
                self.list_memories(Some(p), None, Some("transcript"), 100, 0)?;
            (
                memories
                    .into_iter()
                    .filter(|memory| Self::should_include_in_context(memory, proj_ref, mode))
                    .collect::<Vec<_>>(),
                total,
            )
        } else {
            (vec![], 0)
        };
        let prefs = self.global_context_memories("preference", 50)?;
        let patterns = self.global_context_memories("pattern", 50)?;
        let (snippets, _) = self.list_memories(None, Some("snippet"), None, 20, 0)?;
        let snippets = snippets.into_iter().filter(|memory| Self::should_include_in_context(memory, proj_ref, mode));
        let scope_memories = self.list_scope_memories(proj_ref, scope, mode, 20)?;

        Ok(serde_json::json!({
            "mode": mode.as_str(),
            "project": proj_ref.unwrap_or("none"),
            "project_memories": proj_total,
            "global_preferences": prefs.len(),
            "global_patterns": patterns.len(),
            "context": {
                "scope": scope_memories.iter().map(|m| serde_json::json!({"kind":m.kind,"content":m.content,"tags":m.tags,"importance":m.importance})).collect::<Vec<_>>(),
                "project": proj_memories.iter().map(|m| serde_json::json!({"kind":m.kind,"content":m.content,"tags":m.tags,"importance":m.importance})).collect::<Vec<_>>(),
                "preferences": prefs.iter().map(|m| &m.content).collect::<Vec<_>>(),
                "patterns": patterns.iter().map(|m| serde_json::json!({"content":m.content,"tags":m.tags})).collect::<Vec<_>>(),
                "snippets": snippets.map(|m| serde_json::json!({"content":m.content,"tags":m.tags})).collect::<Vec<_>>(),
            }
        }))
    }

    // ─── RECALL (auto-context loader) ─────────────────

    /// The context of a session. When its hints were searched without the
    /// embedding model, the answer says so, as `search_memory` does.
    pub fn recall(&self, request: &RecallRequest) -> Result<serde_json::Value, String> {
        let mut recalled = self.recall_from_store(request)?;
        let searched = request.hints.is_some_and(|hints| !hints.trim().is_empty());
        if searched && crate::embedding::model_is_down() {
            recalled["warning"] = serde_json::json!(SearchConfidence::WORDS_ONLY);
            if let Some(text) = recalled.get("compact").and_then(|compact| compact.as_str()) {
                recalled["compact"] = serde_json::json!(format!("! {}\n{}", SearchConfidence::WORDS_ONLY, text));
            }
        }
        Ok(recalled)
    }

    fn recall_from_store(&self, request: &RecallRequest) -> Result<serde_json::Value, String> {
        let RecallRequest { project, working_dir, hints, mode, explain, compact, scope } = *request;
        // ~4 chars per token — 800 token budget = 3200 chars for memories
        const TOKEN_BUDGET_CHARS: usize = 3200;
        /// Requests without an answer listed at the top of a recall.
        const MAX_WAITING_RECALLED: usize = 5;

        let proj_name = self.context_project(project, working_dir)?;
        let proj_ref = proj_name.as_deref();
        let hint_terms: Vec<String> = hints
            .unwrap_or_default()
            .split_whitespace()
            .map(|term: &str| {
                term.trim_matches(|character: char| {
                    !character.is_alphanumeric() && character != '-' && character != '_'
                })
                .to_ascii_lowercase()
            })
            .filter(|term: &String| term.len() > 2)
            .collect();
        let hint_entity_keys = Self::entity_overlap_keys(hints.unwrap_or_default(), proj_ref);

        let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut used_chars: usize = 0;
        let mut fits = |memory: &Memory| {
            let cost = Self::recall_cost(&memory.content, compact);
            if cost > TOKEN_BUDGET_CHARS - used_chars || !seen_ids.insert(memory.id.clone()) {
                return false;
            }
            used_chars += cost;
            true
        };

        // A pin has one route into the answer. Only eligible pins that
        // missed the budget count as omitted, never pins we may not show.
        let mut pinned_memories = mode.pinned_for_project(self, proj_ref)?;
        let eligible_pins = pinned_memories.len();
        pinned_memories.retain(&mut fits);
        let pinned_omitted = eligible_pins - pinned_memories.len();
        let is_pin = |memory: &Memory| memory.tags.iter().any(|tag| tag == "pinned");
        let ordinary = |memory: &Memory| {
            !is_pin(memory) && Self::should_include_in_context(memory, proj_ref, mode)
        };

        // Task-specific results take precedence over generic critical notes.
        let mut hint_results: Vec<SearchResult> = if let Some(h) = hints {
            if !h.trim().is_empty() {
                let (hits, verdict) = crate::reranking::with_forced_rerank(|| {
                    self.search_at(Utc::now(), h, 10, proj_ref, None, None, None)
                })?;
                let historical = crate::temporal::is_enabled() && crate::temporal::boundary::Boundary::parse(h).is_some();
                hits.into_iter()
                    .filter(|_| !historical || !verdict.abstain)
                    .filter(|hit| ordinary(&hit.memory) && fits(&hit.memory))
                    .collect()
            } else {
                vec![]
            }
        } else {
            vec![]
        };

        if hint_results.len() > 1 {
            self.favor_useful(proj_ref, &mut hint_results)?;
        }

        // 2. Critical memories next, but keep them project-safe and hint-aware.
        let critical: Vec<Memory> = {
            let has_contextual_hint = !hint_terms.is_empty();
            let mut candidates: Vec<(i32, Memory)> = self
                .important_memories(4, proj_ref, 30)?
                .into_iter()
                .filter(ordinary)
                .filter(|memory| !Self::is_extracted_skill(memory))
                .map(|memory| {
                    let lowered_content = memory.content.to_ascii_lowercase();
                    let tag_text = memory.tags.join(" ").to_ascii_lowercase();
                    let hint_overlap = hint_terms
                        .iter()
                        .filter(|term| {
                            lowered_content.contains(term.as_str())
                                || tag_text.contains(term.as_str())
                        })
                        .count() as i32;
                    (memory, hint_overlap)
                })
                .filter(|(memory, hint_overlap)| {
                    if let Some(project_name) = proj_ref {
                        if memory.project.as_deref() == Some(project_name) {
                            return true;
                        }
                        memory.project.is_none() && *hint_overlap > 0
                    } else {
                        true
                    }
                })
                .map(|(memory, hint_overlap)| {
                    let project_match =
                        if proj_ref.is_some() && memory.project.as_deref() == proj_ref {
                            8
                        } else if memory.project.is_none() && hint_overlap > 0 {
                            2
                        } else {
                            0
                        };
                    // An unconfirmed absence weighs like the least important memory.
                    let importance = if unverified::is_unverified(&memory) { 1 } else { memory.importance };
                    let score = project_match
                        + (hint_overlap * 4)
                        + (importance * 2)
                        + memory.access_count.min(5);
                    (score, memory)
                })
                .collect();

            candidates.sort_by(|left, right| {
                right
                    .0
                    .cmp(&left.0)
                    .then_with(|| right.1.updated_at.cmp(&left.1.updated_at))
            });

            let critical_limit = if has_contextual_hint {
                3
            } else if proj_ref.is_some() {
                6
            } else {
                12
            };
            candidates
                .into_iter()
                .filter(|(score, _)| *score > 0 || (proj_ref.is_none() && !has_contextual_hint))
                .map(|(_, memory)| memory)
                .filter(&mut fits)
                .take(critical_limit)
                .collect()
        };

        // 3. Scope memories from the same session / thread / window
        let scope_memories = self
            .list_scope_memories(proj_ref, scope, mode, 15)?
            .into_iter()
            .filter(|memory| !is_pin(memory))
            .filter(&mut fits)
            .collect::<Vec<_>>();

        // 4. Project memories (excluding transcripts — too verbose)
        let (proj_memories, proj_total) = if let Some(p) = proj_ref {
            let (all, total) = self.list_memories(Some(p), None, Some("transcript"), 50, 0)?;
            let filtered: Vec<Memory> = all
                .into_iter()
                .filter(ordinary)
                .filter(|memory| !Self::is_extracted_skill(memory))
                .filter(&mut fits)
                .collect();
            (filtered, total)
        } else {
            (vec![], 0)
        };

        // 5. Global preferences + patterns + decisions (with remaining budget)
        let mut global = |kind, candidates, limit| -> Result<Vec<Memory>, String> {
            let mut memories = self.global_context_memories(kind, candidates)?;
            memories.retain(ordinary);
            let mut selected = Self::select_global_context_memories(
                memories, &hint_terms, &hint_entity_keys, proj_ref, limit,
            );
            selected.retain(&mut fits);
            Ok(selected)
        };
        let prefs = global("preference", 20, 12)?;
        let patterns = global("pattern", 15, 10)?;
        let decisions = global("decision", 15, 10)?;

        // Instructions are not memories. Filling the memory budget must not suppress them.
        let global_prompt = self.get_global_prompt(proj_ref, working_dir.filter(|_| proj_ref.is_some()));
        let total: i64 = self.memory_count(None);
        let projects_count: i64 = self.project_count();

        // Alerts are outside the memory budget. They must not disclose an
        // omitted pin, even when the alert would only show its subject.
        let may_alert = |memory: &Memory| {
            Self::should_include_in_context(memory, proj_ref, mode)
                && (!is_pin(memory) || seen_ids.contains(&memory.id))
        };
        let mut waiting = Vec::new();
        let mut waiting_memories = Vec::new();
        for request in self.external_requests(None, true)? {
            if request.project.is_some() && request.project.as_deref() != proj_ref {
                continue;
            }
            let Some(memory) = self.get_memory(&request.id)? else { continue };
            if may_alert(&memory) {
                waiting.push(request);
                waiting_memories.push(memory);
                if waiting.len() == MAX_WAITING_RECALLED {
                    break;
                }
            }
        }
        let waiting_lines = external::waiting_lines(&waiting, MAX_WAITING_RECALLED);
        // What is about to leave, so that someone can keep it: a short list
        // outside the budget, each line a warning more than a context.
        let expiring: Vec<Memory> = self
            .expiring_memories(proj_ref, EXPIRING_WITHIN_DAYS, MAX_EXPIRING_RECALLED)?
            .into_iter()
            .filter(may_alert)
            .collect();

        // One inventory for episode deduplication, secret references and
        // diagnostics. Alerts can repeat a memory, never count it twice.
        let mut selected: Vec<_> = pinned_memories.iter().map(|memory| (memory, "pinned")).collect();
        selected.extend(hint_results.iter().map(|hit| (&hit.memory, "hint")));
        for (source, memories) in [
            ("critical", &critical), ("scope", &scope_memories), ("project", &proj_memories),
            ("preference", &prefs), ("pattern", &patterns), ("decision", &decisions),
        ] {
            selected.extend(memories.iter().map(|memory| (memory, source)));
        }
        for (source, alerts) in [("waiting", &waiting_memories), ("expiring", &expiring)] {
            selected.extend(alerts.iter().filter(|memory| seen_ids.insert(memory.id.clone())).map(|memory| (memory, source)));
        }
        let secrets = vault::secret_references(selected.iter().map(|(memory, _)| *memory));
        let memory_ids: Vec<&str> = selected.iter().map(|(memory, _)| memory.id.as_str()).collect();
        let mut response = serde_json::json!({
            "memory_ids": memory_ids,
            "status": "recalled",
            "mode": mode.as_str(),
            "project": proj_ref.unwrap_or("none"),
            "stats": { "total_memories": total, "projects": projects_count, "pinned_omitted": pinned_omitted },
        });
        if explain {
            let link_boosts = self.build_link_boosts();
            let mut explanations = Vec::with_capacity(selected.len());
            for &(memory, source) in &selected {
                let hit = hint_results.iter().find(|hit| hit.memory.id == memory.id);
                let mut explanation = self.recall_explanation(
                    memory, source, proj_ref, mode, hit.map(|hit| hit.score), &link_boosts,
                );
                if let Some(hit) = hit {
                    explanation["retrieval_sources"] = serde_json::json!(hit.sources);
                }
                explanations.push(explanation);
            }
            response["explain"] = serde_json::json!({
                "budget_chars_used": used_chars,
                "budget_chars_limit": TOKEN_BUDGET_CHARS,
                "selected_count": selected.len(),
                "project_detected": proj_ref,
                "credentials_hidden_in_safe_mode": if mode.includes_credentials() { 0 } else { self.memory_count(Some("credential")) },
                "category_counts": {
                    "critical": critical.len(),
                    "pinned": pinned_memories.len(),
                    "hint": hint_results.len(),
                    "scope": scope_memories.len(),
                    "project": proj_memories.len(),
                    "preferences": prefs.len(),
                    "patterns": patterns.len(),
                    "decisions": decisions.len(),
                    "waiting": selected.iter().filter(|(_, source)| *source == "waiting").count(),
                    "expiring": selected.iter().filter(|(_, source)| *source == "expiring").count(),
                },
                "selected_memories": explanations,
            });
        }
        if compact {
            let mut lines = Vec::new();
            lines.push(format!(
                "# recall | proj:{} | mode:{}",
                proj_ref.unwrap_or("none"),
                mode.as_str()
            ));
            if !waiting_lines.is_empty() {
                lines.push(format!("--- waiting on third parties ---\n{}", waiting_lines.join("\n")));
            }
            if !pinned_memories.is_empty() {
                lines.push(format!(
                    "--- pinned ---\n{}",
                    Self::compress_memories(&pinned_memories)
                ));
            }
            let hint_mems: Vec<Memory> = hint_results.iter().map(|r| r.memory.clone()).collect();
            if !hint_mems.is_empty() {
                lines.push(format!(
                    "--- hints ---\n{}",
                    Self::compress_memories(&hint_mems)
                ));
            }
            if !critical.is_empty() {
                lines.push(format!(
                    "--- critical ---\n{}",
                    Self::compress_memories(&critical)
                ));
            }
            if !scope_memories.is_empty() {
                lines.push(format!(
                    "--- scope ---\n{}",
                    Self::compress_memories(&scope_memories)
                ));
            }
            if !proj_memories.is_empty() {
                lines.push(format!(
                    "--- project ---\n{}",
                    Self::compress_memories(&proj_memories)
                ));
            }
            if !prefs.is_empty() {
                lines.push(format!(
                    "--- prefs ---\n{}",
                    Self::compress_memories(&prefs)
                ));
            }
            if !patterns.is_empty() {
                lines.push(format!(
                    "--- patterns ---\n{}",
                    Self::compress_memories(&patterns)
                ));
            }
            if !decisions.is_empty() {
                lines.push(format!(
                    "--- decisions ---\n{}",
                    Self::compress_memories(&decisions)
                ));
            }
            if !expiring.is_empty() {
                let listed: Vec<String> = expiring
                    .iter()
                    .map(|memory| {
                        let day = memory.expires_at.as_deref().map(|at| crate::text::prefix(at, 10)).unwrap_or_default();
                        // A cut line already names its memory.
                        let id = if memory.content.len() > COMPACT_LINE_BYTES {
                            String::new()
                        } else {
                            format!(" [id:{}]", crate::text::prefix(&memory.id, SHORT_ID_LEN))
                        };
                        format!("{}{} | expires:{}", Self::compress_memory(memory), id, day)
                    })
                    .collect();
                lines.push(format!(
                    "--- expiring within {} days (update_memory with expires_at null keeps one) ---\n{}",
                    EXPIRING_WITHIN_DAYS,
                    listed.join("\n")
                ));
            }
            if let Some(gp) = &global_prompt {
                let gp_short = crate::text::preview(gp, 500);
                lines.push(format!("--- global_prompt ---\n{}", gp_short));
            }
            if let Some(listed) = secrets.as_ref().and_then(|s| s["items"].as_array()) {
                let refs: Vec<String> = listed
                    .iter()
                    .map(|item| format!("{} → {} (reveal_secret id={})", item["label"].as_str().unwrap_or(""), item["where"].as_str().unwrap_or(""), item["id"].as_str().unwrap_or("")))
                    .collect();
                lines.push(format!("--- secrets (values never shown) ---\n{}", refs.join("\n")));
            }
            response["compact"] = serde_json::json!(lines.join("\n"));
            return Ok(response);
        }

        response["stats"]["project_memories"] = serde_json::json!(proj_total);
        let sections = serde_json::json!({
            "hint_results": hint_results.iter().map(|r| serde_json::json!({
                "content": r.memory.content, "kind": r.memory.kind, "project": r.memory.project
            })).collect::<Vec<_>>(),
            "critical_memories": critical.iter().map(|m| serde_json::json!({
                "content": m.content, "kind": m.kind, "project": m.project,
                "importance": m.importance
            })).collect::<Vec<_>>(),
            "pinned_memories": pinned_memories.iter().map(|m| serde_json::json!({
                "id": m.id, "content": m.content, "kind": m.kind, "project": m.project,
                "importance": m.importance
            })).collect::<Vec<_>>(),
            "scope_context": scope_memories.iter().map(|m| serde_json::json!({
                "content": m.content, "kind": m.kind, "importance": m.importance
            })).collect::<Vec<_>>(),
            "project_context": proj_memories.iter().map(|m| serde_json::json!({
                "content": m.content, "kind": m.kind, "importance": m.importance
            })).collect::<Vec<_>>(),
            "preferences": prefs.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            "patterns": patterns.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            "decisions": decisions.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            "global_prompt": global_prompt.as_deref().unwrap_or(""),
        });
        if let (Some(object), serde_json::Value::Object(sections)) = (response.as_object_mut(), sections) {
            object.extend(sections);
        }
        if !expiring.is_empty() {
            response["expiring_soon"] = serde_json::json!(expiring
                .iter()
                .map(|m| serde_json::json!({
                    "id": m.id, "content": m.content, "kind": m.kind, "project": m.project,
                    "importance": m.importance, "expires_at": m.expires_at
                }))
                .collect::<Vec<_>>());
        }
        if !waiting.is_empty() {
            response["waiting_on_third_parties"] = serde_json::json!(waiting);
        }
        if let (Some(secrets), Some(object)) = (secrets, response.as_object_mut()) {
            object.insert("secrets".into(), secrets);
        }

        Ok(response)
    }
}
