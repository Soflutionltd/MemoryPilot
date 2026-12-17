//! Conservative relation checks within one retrieved record.
//! Bind roles to a predicate before borrowing evidence from another clause.
use crate::terms;
use std::collections::BTreeSet;

fn has(words: &[String], choices: &str) -> bool {
    choices
        .split_whitespace()
        .any(|key| words.iter().any(|w| w == key))
}

fn starts(words: &[String], prefixes: &str) -> bool {
    prefixes
        .split('|')
        .any(|prefix| words.starts_with(&terms(prefix)))
}

const CURRENCIES: &str = "eur euros euro usd dollars dollar gbp livres pounds chf cad aud yen jpy";
pub fn compatible(q: &[String], text: &str) -> bool {
    // A literal amount identifies the transaction, even if a later record
    // replaces it. Never treat a year or an unrelated number as the amount.
    if !has(q, "currency devise monnaie") {
        return true;
    }
    let words = terms(text);
    let symbol = text.contains(['€', '$', '£', '¥']);
    if !symbol && !has(&words, CURRENCIES) {
        return false;
    }
    q.iter()
        .filter(|w| w.parse::<u64>().is_ok_and(|n| !(1900..=2100).contains(&n)))
        .all(|amount| {
            words.iter().enumerate().any(|(i, w)| {
                w == amount
                    && (has(
                        &words[i.saturating_sub(1)..(i + 2).min(words.len())],
                        CURRENCIES,
                    ) || ['€', '$', '£', '¥'].iter().any(|unit| {
                        let compact = text.replace(' ', "");
                        compact.contains(&format!("{unit}{amount}"))
                            || compact.contains(&format!("{amount}{unit}"))
                    }))
            })
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Send,
    Receive,
    Approve,
    Reject,
    Open,
    Close,
    Buy,
    Teach,
    Meet,
    Store,
    Pay,
}
fn action(word: &str) -> Option<Action> {
    use Action::*;
    Some(match word {
        "sent" | "send" | "sends" | "envoyé" | "envoie" | "expédié" | "transmis"
        | "transferred" | "handed" => Send,
        "received" | "receives" | "receive" | "reçu" | "reçoit" | "réceptionné" => Receive,
        "approved" | "approve" | "validé" | "approuvé" | "accepted" | "accepté" => Approve,
        "rejected" | "reject" | "refused" | "refusé" | "rejeté" => Reject,
        "opens" | "opened" | "opening" | "ouvre" | "ouverture" => Open,
        "closes" | "closed" | "closing" | "ferme" | "fermeture" => Close,
        "bought" | "buy" | "acheter" | "acheté" | "achetée" | "purchased" => Buy,
        "teach" | "teaches" | "taught" | "enseigne" | "enseigné" | "anime" | "dirige" => Teach,
        "meet" | "meeting" | "gather" | "réunit" | "réunir" | "réunion" => Meet,
        "keep" | "keeps" | "store" | "stores" | "kept" | "stored" | "garde" | "conserve"
        | "rangé" | "stocké" => Store,
        "pays" | "paid" | "pay" | "payé" | "paie" => Pay,
        _ => return None,
    })
}

fn denied(words: &[String], at: usize) -> bool {
    has(
        &words[at.saturating_sub(3)..at],
        "not never pas jamais neither ni",
    )
}

// Distinguish a missing subject from the recipient of a transfer.
fn actor_matches(q: &[String], clause: &str) -> bool {
    if !starts(q, "who|qui|par qui|by whom") {
        return true;
    }
    let Some(verb) = q.iter().find_map(|w| action(w)) else {
        return true;
    };
    let words = terms(clause);
    if words.iter().filter(|w| action(w).is_some()).count() > 1 {
        return false;
    }
    words.iter().enumerate().any(|(i, w)| {
        if action(w) != Some(verb) || denied(&words, i) {
            return false;
        }
        let passive = has(&words[i.saturating_sub(2)..i], "was were been été est sont");
        let actors = if passive {
            let Some(by) = words[i..]
                .iter()
                .position(|v| matches!(v.as_str(), "par" | "by"))
            else {
                return false;
            };
            &words[i + by + 1..]
        } else {
            &words[..i]
        };
        actors.iter().any(|w| {
            !q.contains(w)
                && w.chars().count() > 2
                && !has(
                    std::slice::from_ref(w),
                    "the les des notre their from pour dans",
                )
        })
    })
}

// A candidate relation must carry its own requested value type. Restrict
// these checks to the interrogative phrase rather than incidental words.
fn has_value(q: &[String], words: &[String], text: &str) -> bool {
    let head = &q[..q.len().min(5)];
    let asks = |v: &str| has(head, v);
    let says = |v: &str| has(words, v);
    if asks("maximum minimum plafond limite limit upper lower")
        && !says(
            "maximum minimum plafond limite limit upper lower cap ceiling max min seuil threshold",
        )
        && !words.iter().any(|w| w.bytes().any(|b| b.is_ascii_digit()))
    {
        return false;
    }
    if asks("algorithm algorithme codec") && !says("algorithm algorithme codec sha sha1 sha256 sha512 hmac aes blake3 rsa ed25519 argon2 bcrypt chacha20 zstd lz4 gzip deflate brotli av1 vp9") {
        return false;
    }
    // A definite description alone ("the venue") identifies a category,
    // not the specific venue requested. Require naming evidence.
    if starts(q,"which|what|quel|quelle") && has(&head[..head.len().min(2)],"hotel hôtel restaurant venue school university université école fournisseur supplier manufacturer fabricant airline compagnie") {
        let named=text.split_whitespace().collect::<Vec<_>>().windows(2).any(|p|{
            let label=terms(p[0]);
            let name=terms(p[1]);
            label.iter().any(|w|head.contains(w)&&w.chars().count()>2)
                && p[1].starts_with(char::is_uppercase) && name.iter().any(|w|!q.contains(w))
        });
        if !named && !says("named called nommé nommée intitulé intitulée") {return false;}
    }
    if asks("encoding encodage charset")
        && !says("utf utf8 unicode ascii latin1 iso utf16 windows1252 base64")
    {
        return false;
    }
    if asks("material matière matériau bois wood") && !says("bois wood wooden oak chêne cedar cèdre maple érable walnut noyer pine pin metal métal acier steel plastic plastique aluminium aluminum cotton coton canvas toile wool laine leather cuir verre glass pierre stone paper papier soie silk rubber caoutchouc") {return false;}
    if asks("instructor enseignant enseignante professeur teacher") && !says("instructor teacher professeur animateur animatrice taught teaches enseigne dirigé animé coach") {return false;}
    if asks("engine moteur") && !says("engine moteur elasticsearch tantivy lucene meilisearch sqlite postgres mysql redis solr opensearch") {return false;}
    if starts(q, "which team|what team|quelle équipe")
        && !says("team division groupe shift department crew staff service équipe personnel")
    {
        return false;
    }
    if starts(q,"which type of database|what type of database|quel type de base") && !says("postgres postgresql mysql sqlite sql mariadb mongodb oracle redis redb nosql relational relationnelle graph graphe document columnar") {return false;}
    if asks("database base")
        && has(q, "database données")
        && !says("database base postgres mysql sqlite sql mariadb mongodb oracle redis redb")
    {
        return false;
    }
    if starts(q,"what caused|quel événement|quelle cause") && !says("because due caused triggered cause raison puisque parce faute grâce provoqué entraîné déclenché"){return false;}
    if starts(q, "where|où|dans quelle|dans quel") {
        for verb in [Action::Buy, Action::Meet] {
            if verb == Action::Buy && says("sell sold sells vend vente vendu store boutique shop") {
                continue;
            }
            if q.iter().any(|w| action(w) == Some(verb))
                && !words.iter().any(|w| action(w) == Some(verb))
            {
                return false;
            }
        }
        if has(q, "destination arrive arrival terminus") || q.windows(2).any(|p| p == ["run", "to"])
        {
            return says(
                "destination towards toward arrival terminus arrives arrive arrivée jusqu vers to",
            );
        }
    }
    if asks("deadline durée duration time délai") && asks("maximum minimum") && !says("unlimited illimité") && !words.iter().any(|w|w.parse::<u64>().is_ok()) && !says("one two three four five six seven eight nine ten deux trois quatre cinq sept huit neuf dix") {return false;}
    compatible(q, text)
}

// Keep subject and scalar together across coordinated clauses. For
// ambiguous subjects, a value in the competing clause cannot fill the gap.
fn scoped_scalar(q: &[String], text: &str) -> bool {
    let lower = text.to_lowercase();
    let clauses: Vec<_> = lower
        .split([',', ';'])
        .flat_map(|v| v.split(" and "))
        .flat_map(|v| v.split(" et "))
        .flat_map(|v| v.split(" but "))
        .flat_map(|v| v.split(" mais "))
        .map(terms)
        .collect();
    if clauses.len() < 2 {
        return true;
    }
    let names: Vec<_> = text
        .split(|c: char| !c.is_alphabetic())
        .filter(|v| v.starts_with(char::is_uppercase))
        .map(str::to_lowercase)
        .filter(|v| {
            v.chars().count() > 2
                && q.contains(v)
                && !has(
                    std::slice::from_ref(v),
                    "the les pour dans from this when quel quelle",
                )
                && !crate::MONTHS.iter().any(|&(en, fr)| v == en || v == fr)
        })
        .collect();
    if names.is_empty() {
        return true;
    }
    let has_number = |s: &[String]| {
        s.iter()
            .any(|w| w.chars().any(|c| c.is_ascii_digit()) && !q.contains(w))
    };
    if !clauses.iter().any(|s| has_number(s)) {
        return true;
    }
    let mut values = clauses
        .iter()
        .filter(|s| names.iter().any(|v| s.contains(v)) && has_number(s));
    let Some(clause) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }

    let Some(verb) = q.iter().find_map(|w| action(w)) else {
        return true;
    };
    !clauses.iter().flatten().any(|w| action(w) == Some(verb))
        || clause
            .iter()
            .enumerate()
            .any(|(i, w)| action(w) == Some(verb) && !denied(clause, i))
}

pub fn supported(q: &[String], text: &str, scalar: bool, actor: bool) -> bool {
    has_value(q, &terms(text), text)
        && (!scalar || scoped_scalar(q, text))
        && (!actor || actor_matches(q, text))
}

// A producer and a consumer may be linked by a shared object. Extend
// a citation only when the second sentence has a distinct predicate
// and repeats a substantive term, never just a determiner or a pronoun.
pub fn bridge(q: &[String], body: &str) -> bool {
    if body.len() > 512 || body.contains([';', '\n']) {
        return false;
    }
    let Some((first, next)) = body.split_once(". ") else {
        return false;
    };
    if next.contains(". ") {
        return false;
    }
    let left = terms(first);
    let right = terms(next);
    let transport = "sent sends send passes transfers donne transmet envoie confie écrit writes";
    let consume =
        "reads handles consumes receives lit traite reçoit conserve saves stores archives";
    if !has(q, consume) || !has(&left, transport) && !has(&right, transport) {
        return false;
    }
    let shared = left.iter().any(|w| {
        w.chars().count() > 3
            && right.contains(w)
            && !has(
                std::slice::from_ref(w),
                "from then with that this they their dans pour avec cette mais sans",
            )
    });
    shared && has(&right, consume)
        || shared
            && has(&right, transport)
            && right
                .iter()
                .any(|w| matches!(w.as_str(), "to" | "vers" | "au"))
}

// Recipient questions can be expressed from the sender's perspective.
// Require the requested object before the destination marker.
pub fn transfer(q: &[String], sentence: &str) -> bool {
    if !starts(q, "who received|qui reçu|qui reçoit|who receives") {
        return false;
    }
    let tokens: Vec<_> = sentence.split_whitespace().collect();
    let mut sent = false;
    let mut object = false;
    for pair in tokens.windows(2) {
        let word = pair[0]
            .trim_matches(|c: char| !c.is_alphabetic())
            .to_lowercase();
        if matches!(word.as_str(), "never" | "not" | "pas" | "jamais" | "sans") {
            return false;
        }
        if matches!(
            word.as_str(),
            "sent" | "lent" | "gave" | "handed" | "envoyé" | "prêté" | "remis" | "donné" | "confié"
        ) {
            sent = true;
            continue;
        }
        if !sent {
            continue;
        }
        if object && matches!(word.as_str(), "à" | "to") {
            return pair[1].starts_with(char::is_uppercase)
                && terms(pair[1]).iter().any(|w| !q.contains(w));
        }
        object |= word.chars().count() > 3
            && q.contains(&word)
            && !has(std::slice::from_ref(&word), "with from pour dans");
    }
    false
}

// Follow an explicit containment chain within a single note. Never infer
// a link from topic similarity, pronouns or a shared modifier alone.
#[derive(Debug, PartialEq)]
pub enum Path {
    Absent,
    Ambiguous,
    Linked(usize, usize),
}
fn entity(s: &str) -> Vec<String> {
    terms(s)
        .into_iter()
        .filter(|w| {
            !has(
                std::slice::from_ref(w),
                "the le la les des un une du de is est where où se trouve my mon ma mes",
            )
        })
        .collect()
}
pub fn containment(query: &str, note: &str) -> Path {
    let q = terms(query);
    if !starts(&q, "where is|où est|où se trouve") || note.len() > 2048 {
        return Path::Absent;
    }
    let subject = entity(query);
    if subject.is_empty() {
        return Path::Absent;
    }
    let mut edges = Vec::new();
    let mut offset = 0;
    for sentence in note.split_inclusive(['.', ';', '\n']) {
        let start = offset;
        offset += sentence.len();
        let lower = sentence.to_lowercase();
        if lower.contains(" not ")
            || lower.contains(" pas ")
            || lower.contains(" or ")
            || lower.contains(" ou ")
        {
            continue;
        }
        for marker in [
            " is in ",
            " is inside ",
            " is stored in ",
            " est dans ",
            " se trouve dans ",
            " est rangé dans ",
            " est rangée dans ",
        ] {
            if let Some((source, destination)) = lower.split_once(marker) {
                let from = entity(source);
                let to = entity(destination);
                if !from.is_empty() && !to.is_empty() {
                    edges.push((from, to, start, offset));
                }
                break;
            }
        }
    }
    let mut node = &subject;
    let mut visited = BTreeSet::new();
    let mut start = note.len();
    let mut end = 0;
    loop {
        if !visited.insert(node) {
            return Path::Ambiguous;
        }
        let mut next = edges.iter().filter(|e| &e.0 == node);
        let Some(edge) = next.next() else {
            break;
        };
        if next.next().is_some() {
            return Path::Ambiguous;
        }
        start = start.min(edge.2);
        end = end.max(edge.3);
        node = &edge.1;
    }
    if visited.len() >= 3
        && edges.iter().filter(|e| e.2 >= start && e.3 <= end).count() == visited.len() - 1
    {
        Path::Linked(start, end)
    } else {
        Path::Absent
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn containment_is_directed_and_unambiguous() {
        let text = "Le carnet est dans la valise. La valise est dans le placard.";
        assert_eq!(
            containment("Où est le carnet ?", text),
            Path::Linked(0, text.len())
        );
        assert_eq!(containment("Où est le placard ?", text), Path::Absent);
        assert_eq!(
            containment(
                "Where is the key?",
                "The key is in the box. The box is in the key."
            ),
            Path::Ambiguous
        );
        assert_eq!(
            containment(
                "Where is the key?",
                "The key is in the box. The key is in the desk."
            ),
            Path::Ambiguous
        );
        assert_eq!(
            containment(
                "Where is the key?",
                "The key is in the box. The blue box is in Oslo."
            ),
            Path::Absent
        );
    }
    #[test]
    fn link_requires_a_shared_object_and_a_direction() {
        let q = terms("Which service reads the events?");
        assert!(bridge(
            &q,
            "The broker sends a message. The listener reads that message."
        ));
        assert!(!bridge(
            &q,
            "The broker sends a message. Another service reads a file."
        ));
        let q = terms("Who received the package?");
        assert!(transfer(&q, "Sofia sent the package to Morgan."));
        assert!(!transfer(&q, "Sofia never sent the package to Morgan."));
        assert!(!transfer(&q, "Sofia sent the receipt to Morgan."));
    }
    #[test]
    fn binds_values_and_roles() {
        let q = terms("What price did Kira pay?");
        assert!(supported(
            &q,
            "Kira paid 12 euros and Dorian paid 5 euros.",
            true,
            false
        ));
        assert!(!supported(
            &q,
            "Kira paid nothing and Dorian paid 5 euros.",
            true,
            false
        ));
        assert!(!supported(
            &q,
            "Kira received 12 euros and Dorian paid 5 euros.",
            true,
            false
        ));
        let q = terms("Who approved the permit?");
        assert!(actor_matches(&q, "The permit was approved by Amaya."));
        assert!(!actor_matches(&q, "The permit was approved."));
        assert!(!actor_matches(&q, "Amaya did not approve the permit."));
        let q = terms("What currency for the 5600 offer?");
        assert!(!compatible(&q, "The offer was 4600 euros."));
        assert!(compatible(&q, "The offer was 5600 euros."));
    }
}
