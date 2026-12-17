#[derive(Default)]
struct Thread {
    question: String,
    answer: String,
    pending: bool,
    updated: i64,
    answered: i64,
    turns: usize,
    prior: std::collections::VecDeque<String>,
}

fn excerpt(text: &str, limit: usize) -> String {
    let clean = secrets::redact(text);
    let joined = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = joined.chars();
    let mut summary: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        summary.push('…');
    }
    summary
}

fn next_steps(text: &str) -> Vec<String> {
    let mut hints = Vec::new();
    for line in text.lines() {
        let lower = line.to_lowercase();
        if [
            "reste à",
            "à faire",
            "à reprendre",
            "à valider",
            "en attente",
            "bloqué",
            "prochaine étape",
            "pas encore",
            "non installé",
            "pas installé",
            "not yet",
            "blocked",
            "next step",
            "pending",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
        {
            let item = excerpt(line, 240);
            if !hints.contains(&item) {
                hints.push(item);
            }
            if hints.len() == 4 {
                break;
            }
        }
    }
    hints
}

impl Thread {
    fn push(&mut self, role: Role, text: &str, at: &str, since: i64, until: i64) {
        let Ok(at) = DateTime::parse_from_rfc3339(at) else {
            return;
        };
        let stamp = at.timestamp_millis();
        if stamp < since || stamp > until || stamp < self.updated || text.trim().is_empty() {
            return;
        }
        match role {
            Role::User => {
                let text = text.trim_start();
                let text = if text.starts_with("# Files mentioned by the user") {
                    text.split_once("## My request:")
                        .map_or("Attachment without a request", |(_, body)| body.trim())
                } else {
                    text
                };
                if text.starts_with('<') || text.starts_with("# AGENTS.md instructions") {
                    return;
                }
                self.question = excerpt(text, 220);
                self.pending = true;
                self.turns += 1;
            }
            Role::Assistant => {
                if !self.answer.is_empty() && self.answer != text {
                    self.prior.push_front(excerpt(&self.answer, 180));
                    self.prior.truncate(3);
                }
                self.answer = text.to_owned();
                self.answered = stamp;
                self.pending = false;
            }
        }
        self.updated = stamp;
    }
}
