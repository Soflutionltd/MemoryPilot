//! Evidence on the selected passage. Offsets refer to its original UTF-8 bytes.
//! This is an abstention filter, not an entailment model.
use crate::{terms, timeline};

#[derive(Clone, Copy, Debug, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Date,
    Year,
    Time,
    Frequency,
    TimeZone,
    Price,
    Duration,
    Quantity,
    Person,
    Recipient,
    Contact,
    Identifier,
    Reason,
    Place,
    Decision,
    Attribute,
    Passage,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Support {
    pub start: usize,
    pub end: usize,
    kind: Kind,
}

impl Support {
    pub fn needs_contrast(&self) -> bool {
        matches!(self.kind, Kind::Attribute | Kind::Place)
    }
}

fn has(tokens: &[String], lexicon: &str) -> bool {
    lexicon
        .split_whitespace()
        .any(|token| tokens.iter().any(|w| w == token))
}

fn requested(q: &[String]) -> Kind {
    let starts = |patterns: &str| {
        patterns
            .split('|')
            .any(|prefix| q.starts_with(&terms(prefix)))
    };
    let head = &q[..q.len().min(5)];
    if starts("maximum time|what is the maximum time|minimum time|what is the minimum time") {
        return Kind::Duration;
    }
    if starts("who|qui|whose|à qui|par qui|by whom|quel responsable|quelle personne|quel auteur|which person") || has(head,"owner auteur responsable propriétaire contact") && !has(head,"number numéro email adresse") {return Kind::Person;}
    if starts("why|pourquoi|pour quelle raison|what caused|what triggered|what led|quelle cause|quel événement conduit") { return Kind::Reason; }
    if starts("where|où|à quel endroit|à quel emplacement|dans quel lieu|quelle salle|dans quel salon|which room") {return Kind::Place;}
    if has(head, "email courriel téléphone phone") {
        return Kind::Contact;
    }
    if has(head, "year année") && !has(head, "month mois") {
        return Kind::Year;
    }
    if has(head, "date") && !has(head, "qui who") {
        return Kind::Date;
    }
    if starts("how often|how frequently|à quelle fréquence")
        || has(head, "frequency fréquence cadence")
    {
        return Kind::Frequency;
    }
    if starts("à quel moment|at what point") {
        return Kind::Passage;
    }
    if starts("what time zone|which time zone")
        || has(head, "timezone fuseau")
        || has(head, "repère") && has(head, "horaire")
    {
        return Kind::TimeZone;
    }
    if starts("what time|at what time|à quelle heure|quel horaire|quelle heure|which time")
        || has(head, "horaire heure")
    {
        return Kind::Time;
    }
    if starts("how long|combien de temps")
        || has(
            &q[..q.len().min(3)],
            "duration durée délai latency latence delay",
        )
    {
        return Kind::Duration;
    }
    if has(head,"price cost fee salary tarif prix coût coûte montant paie payé payer supplément facture fare rent budget") && !has(head,"decision décision verdict") || starts("how much was|how much did|how much does|how much is") {return Kind::Price;}
    if starts("how many|combien|how much")||has(head,"quantité quantity volume weight poids length largeur capacité taille size diameter diamètre mass masse") {return Kind::Quantity;}
    if has(head,"password passe identifiant identifier code numéro version revision révision commande command format port key clé") && !has(head,"où where emplacement") {return Kind::Identifier;}
    if has(
        head,
        "decision décision verdict approved approval accepted validé retenu approuvé",
    ) {
        return Kind::Decision;
    }
    if starts("what is|what was|which|quel|quelle|quels|quelles|de quelle|dans quelle|en quelle|par quel|à quelle") {return Kind::Attribute;}
    Kind::Passage
}

fn contains_missing(text: &str) -> bool {
    [
        "unknown",
        "not specified",
        "not yet known",
        "not provided",
        "not set",
        "not indicated",
        "pas indiqué",
        "pas encore fixé",
        "not recorded",
        "not disclosed",
        "not available",
        "not decided",
        "to be determined",
        "to be confirmed",
        "tbd",
        "inconnu",
        "inconnue",
        "non renseigné",
        "pas renseigné",
        "non précisé",
        "pas précisé",
        "non communiqué",
        "à déterminer",
        "à confirmer",
        "non défini",
        "aucune information",
    ]
    .iter()
    .any(|p| text.contains(p))
}
fn number(w: &str) -> bool {
    w.bytes().any(|c|c.is_ascii_digit())||"un une deux trois quatre cinq six sept huit neuf dix zero zéro one two three four five seven eight nine ten half moitié".split_whitespace().any(|v|w==v)
}
fn clock(s: &str) -> bool {
    s.split(|c: char| !c.is_ascii_digit() && !matches!(c, 'h' | ':'))
        .any(|part| {
            part.split_once(['h', ':']).is_some_and(|(h, m)| {
                h.parse::<u8>().is_ok_and(|n| n < 24)
                    && (m.len() == 2 && m.parse::<u8>().is_ok_and(|n| n < 60)
                        || part.ends_with('h') && m.is_empty())
            })
        })
}
pub fn named_actor(q: &[String], s: &str) -> bool {
    named_participant(q, s, false)
}
fn named_participant(q: &[String], s: &str, recipient: bool) -> bool {
    if recipient {
        return s
            .split_whitespace()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|p| {
                p[0] == "à"
                    && p[1].starts_with(char::is_uppercase)
                    && terms(p[1]).iter().any(|w| !q.contains(w))
            });
    }
    // A definite role acting as the grammatical subject can identify an actor.
    let words = terms(s);
    if words.windows(3).any(|p| matches!(p[0].as_str(),"le"|"la"|"the")
        && has(&p[1..2],"director manager driver instructor teacher conductor captain guide chef responsable professeur pilote gardien directeur directrice")
        && has(&p[2..],"will must shall handles manages takes doit gère prend assure")) {
        return true;
    }
    let normalized = s.to_lowercase();
    let mut previous = "";
    for (count, word) in s
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| !w.is_empty())
        .enumerate()
    {
        let lower = word.to_lowercase();
        let name=word.starts_with(char::is_uppercase) && word.chars().count()>1 && !q.contains(&lower)
            && !"on it we the our his her their le la les notre pour sur en nous il elle they un une des this at from since in for after during by au depuis when avant après until lundi mardi mercredi jeudi vendredi saturday sunday monday tuesday wednesday thursday friday".split_whitespace().any(|w|w==lower)
            && !crate::MONTHS.iter().any(|&(en,fr)|lower==en||lower==fr);
        if name
            && !matches!(
                previous,
                "in" | "at" | "from" | "near" | "chez" | "dans" | "sur"
            )
            && (count == 0
                || matches!(
                    previous,
                    "par" | "by" | "is" | "est" | "owner" | "responsable" | "assigned"
                )
                || previous == "to"
                    && has(q, "whose owns owner")
                    && (normalized.contains("belong to ")
                        || normalized.contains("belongs to ")
                        || normalized.contains("belonging to "))
                || matches!(previous, "pour" | "for" | "to" | "à")
                    && has(
                        q,
                        "reçoit reçoit-elle reçoit-il destinataire recipient receives",
                    )
                || count < 6 && normalized.contains(" qui ")
                || count < 6 && timeline::dated(&terms(s)))
        {
            return true;
        }
        // Keep a borrowed token. French accents are preserved.
        previous = word;
    }
    false
}

fn supports(kind: Kind, q: &[String], text: &str, words: &[String]) -> bool {
    let lower = text.to_lowercase();
    if contains_missing(&lower) {
        return false;
    }
    let mentions = |lexicon: &str| has(words, lexicon);
    let asks = |lexicon: &str| has(q, lexicon);
    let novel = |w: &String| !q.contains(w);
    let value = words
        .iter()
        .any(|w| novel(w) && number(w) && !matches!(w.parse::<u32>(), Ok(1900..=2100)));
    let novel_text = words.iter().any(|w| {
        novel(w)
            && w.chars().count() >= 3
            && !matches!(
                w.as_str(),
                "the"
                    | "les"
                    | "des"
                    | "une"
                    | "and"
                    | "est"
                    | "was"
                    | "has"
                    | "are"
                    | "for"
                    | "not"
                    | "this"
                    | "dans"
                    | "avec"
                    | "pour"
                    | "sur"
            )
    });
    let head = &q[..q.len().min(5)];
    // Reject dimensions and technical attributes without a compatible value.
    if has(head, "épaisseur thickness hauteur height largeur width")
        && !(value
            && mentions("mm cm km mètre mètres meter meters millimeters inches inch feet foot"))
    {
        return false;
    }
    if has(head,"protocol protocole") && !mentions("protocol protocole http https tcp udp websocket grpc smtp mqtt tls ftp sftp ssh quic amqp") {return false;}
    if has(head, "filesystem") && !mentions("filesystem apfs ext4 ntfs fat32 exfat zfs btrfs xfs") {
        return false;
    }
    if has(head, "moteur engine")
        && asks("données database")
        && !mentions(
            "moteur engine postgres postgresql sqlite mysql mariadb mongodb redis oracle redb",
        )
    {
        return false;
    }
    if has(head,"colour color couleur teinte") &&
        !mentions("crème cream navy beige ivoire ivory cyan olive bronze rouge red bleu blue vert green noir black blanc white jaune yellow orange violet mauve pink rose purple gris grey gray brun brown marron turquoise beige argent doré gold silver") && !text.contains('#') {
        return false;
    }
    if has(head, "channel canal")
        && !mentions(
            "channel canal mail email phone téléphone sms courriel webhook radio chat notification",
        )
    {
        return false;
    }
    if has(head, "variété variety cultivar breed race typeface police")
        && !mentions(
            "variété variety cultivar breed race typeface police named nommée appelé appelée",
        )
    {
        return false;
    }
    if (has(head, "appelle prénom surname") || q.starts_with(&terms("what is the name")))
        && !text
            .split_whitespace()
            .skip(1)
            .any(|token| token.starts_with(char::is_uppercase) && terms(token).iter().any(novel))
    {
        return false;
    }
    match kind {
        Kind::Frequency=>mentions("daily weekly monthly nightly hourly annually quotidiennement régulièrement chaque every toutes tous") && novel_text,
        Kind::TimeZone=>mentions("utc gmt cet cest est pst universel universal timezone fuseau") && novel_text,
        Kind::Price=> {
            let currency=|w:&str| matches!(w,"eur"|"usd"|"gbp"|"dollars"|"dollar"|"euros"|"euro"|"pounds"|"livres"|"chf");
            mentions("free gratuit gratuite offert") || words.iter().enumerate().any(|(i,w)|{
                number(w) && novel(w) && !matches!(w.parse::<u16>(),Ok(1900..=2100))
                && (words[i.saturating_sub(2)..(i+3).min(words.len())].iter().any(|t|currency(t)) ||
                ['€','$','£'].iter().any(|unit|lower.contains(&format!("{unit}{w}"))||lower.contains(&format!("{w}{unit}"))||lower.contains(&format!("{w} {unit}"))||lower.contains(&format!("{unit} {w}"))))
            })
        }
        Kind::Contact=>text.contains('@')||text.bytes().filter(u8::is_ascii_digit).count()>=7,
        Kind::Date=>timeline::dated(words) || mentions("today tomorrow yesterday hier aujourd demain") || words.iter().any(|w|crate::MONTHS.iter().any(|&(en,fr)|w==en||w==fr)) && value,
        Kind::Year=>words.iter().any(|w|novel(w)&&matches!(w.parse::<u16>(),Ok(1000..=2999))),
        Kind::Time=>{
            let end="end ends close closes finish finishes until fin finit termine fermeture ferme";
            let clocks=lower.split_whitespace().filter(|w|clock(w)).count();
            (!asks(end)||mentions(end)||clocks>=2) && (clock(&lower)||mentions("noon midnight midi minuit am pm")||lower.contains(" h ")&&value)
        },
        Kind::Duration=>mentions("overnight nuit lendemain immediately immédiatement") || value && (mentions("hours hour heure heures minutes minute jours jour days day weeks semaine semaines months mois years ans seconds secondes ms")||words.iter().any(|w|number(w)&&w.ends_with(['h','s']))),
        Kind::Quantity=>{
            if mentions("none aucun aucune"){return true;}
            if has(head,"quantité quantity volume") && asks("données bytes octets storage stockage data mémoire memory") {
                return value && mentions("bits octets bytes ko kio kib kb mo mio mib mb go gio gib gb to tio tib tb");
            }
            if has(head,"quantité quantity volume poids weight") {
                return value && mentions("kg mg grammes grams gramme litres liters litre ml oz pounds livres tasses cups cuillères tablespoons kilogrammes");
            }
            value
        },
        Kind::Person=>named_actor(q,text),
        Kind::Recipient=>named_participant(q,text,true),
        Kind::Reason=>novel_text && (mentions("because parce due therefore since avoid prevent causing caused cause venant venait car puisque afin pour éviter empêchait donc faute grâce raison")||lower.contains(" to ") && !asks("cause caused conduit triggered")||lower.contains(" so ") || mentions("fail fails instead rather than not")),
        Kind::Place=>novel_text&&mentions("in on at by behind beside underneath near inside outside under above with from within between left right next top dans sur sous près côté entre derrière devant dessus dessous au chez vers salle salon étage rue") ,
        Kind::Decision=>mentions("approved rejected declined accepted final confirmed agreed cancelled validé validée retenu retenue refusé rejeté approuvé accepté annulé décision"),
        Kind::Identifier if asks("port")=>words.windows(2).any(|p|p[0]=="port"&&p[1].parse::<u16>().is_ok()),
        Kind::Identifier if asks("version revision révision")=>value&&mentions("version revision révision release édition edition"),
        Kind::Identifier if asks("commande command")=>text.contains(['`','/'])||lower.contains("--")||mentions("command commande run exécuter"),
        Kind::Identifier if asks("format")=>mentions("format json xml csv yaml toml zip gzip tar parquet pdf png jpg binary binaire"),
        Kind::Identifier=>novel_text,
        Kind::Attribute|Kind::Passage=>{
            if asks("names noms") && text.split_whitespace().filter(|w|w.starts_with(char::is_uppercase)&&!q.contains(&w.to_lowercase())).count()<2 {return false;}
            if asks("moyen channel") && !mentions("via par by using email mail téléphone phone canal channel") {return false;}
            novel_text||value
        },
    }
}

// A historical sentence can be the best lexical hit even though the
// requested exception or continuing policy is expressed later.
fn qualify(q: &[String], body: &str, mut span: Support) -> Option<Support> {
    if !matches!(span.kind, Kind::Attribute | Kind::Passage | Kind::Place) {
        return Some(span);
    }
    let first = terms(&body[span.start..span.end]);
    let current = has(
        q,
        "now currently still désormais encore toujours actuellement",
    ) && has(
        &first,
        "before previously formerly until avant auparavant autrefois",
    ) && !has(
        &first,
        "remains remain continues continue still reste restent demeure demeurent now désormais",
    );
    let conditional = has(q, "if when whenever lorsque quand si")
        && !has(&first, "if when whenever lorsque quand si");
    if !current && !conditional {
        return Some(span);
    }
    let mut offset = span.end;
    let mut match_end = None;
    for sentence in body[span.end..].split_inclusive(['.', '!', '?', ';', '\n']) {
        offset += sentence.len();
        if offset - span.start > 640 {
            break;
        }
        let words = terms(sentence);
        if !words.iter().any(|w| {
            w.chars().count() > 3
                && first.contains(w)
                && !has(
                    std::slice::from_ref(w),
                    "dans avec pour from this that will their they pour",
                )
        }) {
            continue;
        }
        let continuity=has(&words,"remains remain continues continue still reste restent demeure demeurent now désormais actuellement");
        let condition = has(&words, "if when whenever lorsque quand cas condition");
        if current
            && (!continuity
                || !words.iter().any(|w| {
                    q.contains(w)
                && !first.contains(w)
                && w.chars().count() > 3
                && !has(
                    std::slice::from_ref(w),
                    "still now currently encore toujours handles handled uses used remains remain",
                )
                }))
        {
            continue;
        }
        if !current && !condition {
            continue;
        }
        if contains_missing(&sentence.to_lowercase()) || match_end.is_some() {
            return None;
        }
        match_end = Some(offset);
    }
    if let Some(end) = match_end {
        span.end = end;
    } else if current {
        return None;
    }
    Some(span)
}

pub fn locate_query(query: &str, q: &[String], body: &str) -> Option<Support> {
    // Tokenization removes single-letter prepositions, including French "à".
    let lower = query.trim_start().to_lowercase();
    let kind = if lower.starts_with("à qui ") || lower.starts_with("a qui ") {
        Kind::Recipient
    } else {
        requested(q)
    };
    use crate::relations::{self, Path};
    if kind == Kind::Place && !contains_missing(&body.to_lowercase()) {
        match relations::containment(query, body) {
            Path::Linked(start, end) => return Some(Support { start, end, kind }),
            Path::Ambiguous => return None,
            Path::Absent => {}
        }
    }
    if kind == Kind::Person {
        let mut start = 0;
        for sentence in body.split_inclusive(['.', ';', '\n']) {
            if !contains_missing(&sentence.to_lowercase()) && relations::transfer(q, sentence) {
                return Some(Support {
                    start,
                    end: start + sentence.len(),
                    kind: Kind::Recipient,
                });
            }
            start += sentence.len();
        }
    }
    let mut support = locate_kind(kind, q, body)?;
    if matches!(kind, Kind::Passage | Kind::Attribute)
        && !contains_missing(&body.to_lowercase())
        && relations::bridge(q, body)
    {
        support.start = 0;
        support.end = body.len();
    }
    let support = qualify(q, body, support)?;
    let scalar = matches!(
        kind,
        Kind::Price | Kind::Quantity | Kind::Duration | Kind::Time
    );
    relations::supported(
        q,
        &body[support.start..support.end],
        scalar,
        kind == Kind::Person,
    )
    .then_some(support)
}

#[cfg(test)]
fn locate(q: &[String], body: &str) -> Option<Support> {
    locate_kind(requested(q), q, body)
}

fn locate_kind(kind: Kind, q: &[String], body: &str) -> Option<Support> {
    // A brief explanation may put the action and its consequence in adjacent sentences.
    // Keep the entire bounded passage for open questions, never mix scalar facts.
    if matches!(kind, Kind::Passage | Kind::Attribute | Kind::Reason)
        && body.len() <= 384
        && !body.contains(['\n', ';'])
    {
        if let Some((first, second)) = body.split_once(". ") {
            let continuation = second.trim();
            let linked = !continuation.contains(". ")
                && !continuation.is_empty()
                && !continuation.split_whitespace().skip(1).any(|word| {
                    word.starts_with(char::is_uppercase) && !q.contains(&word.to_lowercase())
                })
                && !contains_missing(&body.to_lowercase());
            let words = terms(body);
            if linked && !first.is_empty() && (supports(kind,q,body,&words)
                || kind==Kind::Reason && has(&terms(continuation),"risk risks easily damage damages prevents cause causes risque facilement endommage empêche")) {
                return Some(Support{start:0,end:body.len(),kind});
            }
        }
    }
    let mut offset = 0;
    let mut best = None;
    let mut best_score = 0;
    let mut anchors = Vec::new();
    for token in body.split(|c: char| !c.is_alphabetic()) {
        let term = token.to_lowercase();
        if token.starts_with(char::is_uppercase) && term.chars().count()>2 && q.contains(&term)
            && !has(std::slice::from_ref(&term),"the les des pour depuis sur notre this that quel quelle which what when who where nous ils elle dans une")
            && !crate::MONTHS.iter().any(|&(en,fr)| term==en||term==fr) {
            anchors.push(term);
        }
    }
    let boundaries = body
        .char_indices()
        .filter_map(|(i, c)| {
            let after = i + c.len_utf8();
            (matches!(c, ';' | '\n')
                || matches!(c, '.' | '!' | '?') && body[after..].starts_with(char::is_whitespace))
            .then_some(after)
        })
        .chain(std::iter::once(body.len()));
    for end in boundaries {
        let part = &body[offset..end];
        let mut start = offset + part.len() - part.trim_start().len();
        offset += part.len();
        let text = part.trim();
        if text.is_empty() {
            continue;
        }
        let words = terms(text);
        if anchors.iter().any(|anchor| !words.contains(anchor)) {
            // A dated continuation can resolve the subject of the preceding sentence.
            if kind != Kind::Time
                || !timeline::dated(q)
                || !timeline::dated(&words)
                || !timeline::compatible(q, &words)
                || text.split_whitespace().skip(1).any(|word| {
                    word.starts_with(char::is_uppercase) && !q.contains(&word.to_lowercase())
                })
            {
                continue;
            }
            let context = body[..start].trim_end().trim_end_matches(['.', '!', '?']);
            let previous = context
                .rsplit(['.', '!', '?', ';', '\n'])
                .next()?
                .trim_start();
            if previous.is_empty() || anchors.iter().any(|a| !terms(previous).contains(a)) {
                continue;
            }
            start = context.len() - previous.len();
        }
        if !supports(kind, q, text, &words) {
            continue;
        }
        let score = words
            .iter()
            .filter(|w| w.chars().count() > 3 && q.contains(w))
            .count();
        if best.is_none() || score > best_score {
            best = Some(Support {
                start,
                end: offset - (part.len() - part.trim_end().len()),
                kind,
            });
            best_score = score;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_incompatible_dimensions() {
        assert!(locate(
            &terms("Quelle quantité de sucre ?"),
            "Laisser le sucre reposer deux jours."
        )
        .is_none());
        assert!(locate(
            &terms("How frequently does the server connect?"),
            "The server connects immediately."
        )
        .is_none());
        assert!(locate(
            &terms("How often is the room cleaned?"),
            "The room is cleaned daily."
        )
        .is_some());
        assert!(locate(
            &terms("Who will take the group?"),
            "The guide will take the group."
        )
        .is_some());
    }
    #[test]
    fn keeps_qualifying_clauses() {
        let q = terms("Which printer still handles envelopes?");
        let old = "Previously the printer handled labels.";
        let text = format!("{old} The printer still handles envelopes.");
        let span = Support {
            start: 0,
            end: old.len(),
            kind: Kind::Attribute,
        };
        assert_eq!(qualify(&q, &text, span).unwrap().end, text.len());
        assert!(qualify(&q, old, span).is_none());
        let other = format!("{old} The printer still handles posters.");
        assert!(qualify(&q, &other, span).is_none());
        let first = "Le portail protège le dossier.";
        let both = format!("{first} En cas de panne le dossier reste privé.");
        let evidence = Support {
            start: 0,
            end: first.len(),
            kind: Kind::Attribute,
        };
        assert_eq!(
            qualify(
                &terms("Quel dossier est protégé si le portail tombe en panne ?"),
                &both,
                evidence
            )
            .unwrap()
            .end,
            both.len()
        );
    }
    #[test]
    fn distinguishes_sender_and_recipient() {
        let text = "Le colis est confié à Cassandre.";
        let query = "À qui le colis est-il confié ?";
        assert!(locate_query(query, &terms(query), text).is_some());
        let query = "Qui a confié le colis ?";
        assert!(locate_query(query, &terms(query), text).is_none());
    }
    #[test]
    fn ownership_requires_a_relation_and_quantities_keep_units() {
        assert!(locate(&terms("Who owns the keys?"), "The keys belong to Amelia.").is_some());
        assert!(locate(
            &terms("Who owns the keys?"),
            "The keys were sent to Prague."
        )
        .is_none());
        let query = terms("Quelle quantité de données peut-on stocker ?");
        assert!(locate(&query, "Le stockage est limité à 8 Gio.").is_some());
        assert!(locate(&query, "Le stockage expire dans 8 jours.").is_none());
    }
    #[test]
    fn only_a_price_for_the_right_subject() {
        let query = terms("Quel est le prix du forfait Azur ?");
        assert!(locate(&query, "Azur est disponible. Sable coûte 9 euros.").is_none());
        let note = "Résumé. Azur coûte 9.50 euros. Sable coûte 10 euros.";
        let proof = locate(&query, note).unwrap();
        assert_eq!(&note[proof.start..proof.end], "Azur coûte 9.50 euros.");
        assert_eq!(proof.kind, Kind::Price);
    }
    #[test]
    fn distinguishes_times_and_missing_values() {
        let q = terms("What time does the library close?");
        for text in [
            "The library opens at 10:00.",
            "The library will close in 2028.",
            "Closing time not set.",
        ] {
            assert!(locate(&q, text).is_none());
        }
        assert!(locate(&q, "The library closes at 17:30.").is_some());
        assert!(locate(
            &terms("Quel est le prix ?"),
            "Le prix est à confirmer, estimation 18 euros."
        )
        .is_none());
    }
    #[test]
    fn keeps_an_email_intact() {
        let text = "Résumé. Email info@example.org.";
        let span = locate(&terms("What is the email address?"), text).unwrap();
        assert_eq!(&text[span.start..span.end], "Email info@example.org.");
    }
}
