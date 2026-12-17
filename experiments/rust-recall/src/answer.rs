//! A relevant document can still omit the attribute being asked about.
fn has(words: &[String], group: &[&str]) -> bool {
    words.iter().any(|w| group.contains(&w.as_str()))
}
// A file name is not a request for a person’s name.
// Date ranges have already been checked on spans. Do not require the
// literal boundary year in a document from another year.
pub fn constraints(query: &[String]) -> Vec<String> {
    let dated = crate::timeline::dated(query);
    query
        .iter()
        .enumerate()
        .filter(|(i, w)| {
            !(dated && matches!(w.parse::<u16>(), Ok(1000..=9999))
                || *i > 0 && matches!(query[*i - 1].as_str(), "file" | "folder") && *w == "name")
        })
        .map(|(_, w)| w.clone())
        .collect()
}
fn quantity_word(word: &str) -> bool {
    matches!(word.parse::<u64>(), Ok(n) if !(1900..=2100).contains(&n))
        || matches!(
            word,
            "zero"
                | "zéro"
                | "one"
                | "un"
                | "une"
                | "two"
                | "deux"
                | "three"
                | "trois"
                | "four"
                | "quatre"
                | "five"
                | "cinq"
                | "six"
                | "seven"
                | "sept"
                | "eight"
                | "huit"
                | "nine"
                | "neuf"
                | "ten"
                | "dix"
        )
}
fn same_unit(a: &str, b: &str) -> bool {
    if a.trim_end_matches('s') == b.trim_end_matches('s') {
        return true;
    }
    [
        &[
            "personnes",
            "personne",
            "participants",
            "people",
            "attendees",
            "guests",
            "invités",
        ][..],
        &["days", "jours", "day", "jour"],
        &["hours", "heures", "hour", "heure"],
        &["weeks", "semaines", "week", "semaine"],
        &["months", "mois", "month"],
    ]
    .iter()
    .any(|group| group.contains(&a) && group.contains(&b))
}
pub fn supported(query: &str, q: &[String], body: &str, words: &[String]) -> bool {
    let asks = |values: &[&str]| has(q, values);
    let mentions = |values: &[&str]| has(words, values);
    let number = words.iter().any(|w| {
        w.bytes().any(|b| b.is_ascii_digit()) && !matches!(w.parse::<u16>(), Ok(1900..=2100))
    });
    // A year or a count of unrelated items cannot substantiate a quantity.
    if let Some(position) = q
        .iter()
        .position(|w| matches!(w.as_str(), "many" | "combien"))
    {
        let noun = q[position + 1..]
            .iter()
            .find(|w| !matches!(w.as_str(), "de" | "des"));
        if let Some(noun) = noun {
            if !matches!(
                noun.as_str(),
                "temps" | "coûte" | "coûtent" | "cost" | "fois"
            ) {
                let found = words.iter().enumerate().any(|(i, w)| {
                    if !quantity_word(w) {
                        return false;
                    }
                    words[i + 1..]
                        .iter()
                        .take(3)
                        .any(|unit| same_unit(noun, unit))
                });
                if !found {
                    return false;
                }
            }
        }
    }
    if asks(&["email", "courriel", "mail"])
        && !body.split_whitespace().any(|part| {
            part.split_once('@')
                .is_some_and(|(user, domain)| !user.is_empty() && domain.contains('.'))
        })
    {
        return false;
    }
    if asks(&["numéro", "number", "serial", "identifier", "identifiant"]) && !number {
        return false;
    }
    let vendor = [
        "brand",
        "marque",
        "constructeur",
        "fabricant",
        "manufacturer",
        "manufactured",
        "supplier",
        "vendor",
        "fournisseur",
        "entreprise",
        "company",
        "société",
    ];
    if asks(&vendor)
        && !mentions(&vendor)
        && !mentions(&[
            "by",
            "par",
            "fourni",
            "fournie",
            "fabriqué",
            "fabriquée",
            "provided",
            "supplied",
        ])
    {
        return false;
    }
    if asks(&["date", "dated", "daté", "datée"]) && !crate::timeline::dated(words) {
        return false;
    }
    for attribute in [
        &[
            "titre",
            "title",
            "intitulé",
            "titled",
            "intitulée",
            "called",
            "nommé",
            "named",
        ][..],
        &["chapitre", "chapter", "chapters", "chapitres"],
    ] {
        if asks(&attribute[..2]) && !mentions(attribute) {
            return false;
        }
    }
    let cost = [
        "prix",
        "coût",
        "coûte",
        "tarif",
        "cost",
        "price",
        "fee",
        "fare",
        "tarification",
        "coûtent",
        "salary",
        "salaire",
        "bill",
        "chargeable",
        "montant",
    ];
    if asks(&cost)
        && !(number
            && (body.contains(['€', '$', '£'])
                || mentions(&cost)
                || mentions(&["dollars", "euros", "euro", "usd", "eur"]))
            || mentions(&["free", "gratuit", "gratuite"]))
    {
        return false;
    }
    if asks(&["fréquence", "often", "frequency", "intervalle"])
        && !mentions(&[
            "daily",
            "weekly",
            "monthly",
            "hourly",
            "every",
            "chaque",
            "fois",
            "toutes",
            "tous",
            "quotidien",
            "hebdomadaire",
        ])
    {
        return false;
    }
    for units in [
        &[
            "liter",
            "liters",
            "litre",
            "litres",
            "volume",
            "capacity",
            "capacité",
            "ml",
        ][..],
        &[
            "kilograms",
            "kilogrammes",
            "poids",
            "weight",
            "kg",
            "grammes",
            "grams",
        ],
        &[
            "millimeters",
            "millimètres",
            "focal",
            "focale",
            "mm",
            "centimètres",
            "cm",
        ],
        &[
            "temperature",
            "température",
            "degrés",
            "degrees",
            "celsius",
            "fahrenheit",
        ],
        &["distance", "kilomètres", "miles", "km"],
        &["âge", "age", "ans", "years", "old"],
    ] {
        if asks(units) && !asks(&["old", "years", "ans"]) && !(number && mentions(units)) {
            return false;
        }
    }
    if asks(&["delay", "délai", "durée", "duration", "latency", "latence"])
        && !mentions(&[
            "seconds",
            "secondes",
            "ms",
            "minutes",
            "hours",
            "heures",
            "days",
            "jours",
            "instant",
            "immediate",
            "immédiat",
            "overnight",
        ])
        && !words.iter().any(|w| {
            w.starts_with(|c: char| c.is_ascii_digit())
                && ["ms", "s", "min", "h"].iter().any(|unit| {
                    w.strip_suffix(unit)
                        .is_some_and(|n| n.parse::<u32>().is_ok())
                })
        })
    {
        return false;
    }
    if asks(&["transporteur", "carrier", "courier"])
        && !mentions(&[
            "transporteur",
            "carrier",
            "courier",
            "shipped",
            "livré",
            "poste",
        ])
    {
        return false;
    }
    if q.first()
        .is_some_and(|s| matches!(s.as_str(), "who" | "qui"))
    {
        // The general tokenizer skips one-letter words, including French
        // prepositions. Keep recipient questions distinct from actor questions.
        let lower = query.trim_start().to_lowercase();
        if lower.starts_with("à qui ") || lower.starts_with("a qui ") {
            let mut parts = body.split_whitespace().peekable();
            let mut previous = "";
            while let Some(part) = parts.next() {
                let relation = previous.to_lowercase();
                if matches!(part, "à" | "À")
                    && [
                        "confi",
                        "propos",
                        "attribu",
                        "adress",
                        "transmis",
                        "remis",
                        "donn",
                        "offert",
                        "destin",
                        "appartien",
                        "versé",
                        "dédié",
                    ]
                    .iter()
                    .any(|stem| relation.starts_with(stem))
                    && parts.peek().is_some_and(|name| {
                        let entity = name.trim_end_matches(|c: char| !c.is_alphabetic());
                        entity.starts_with(char::is_uppercase)
                            && !q.contains(&entity.to_lowercase())
                    })
                {
                    return true;
                }
                previous = part;
            }
            return false;
        }
        let agent = body
            .split(|c: char| !c.is_alphabetic())
            .find(|w| !w.is_empty())
            .is_some_and(|w| {
                let lower = w.to_lowercase();
                w.starts_with(char::is_uppercase)
                    && !q.contains(&lower)
                    && !matches!(
                        lower.as_str(),
                        "the"
                            | "les"
                            | "des"
                            | "pour"
                            | "dans"
                            | "notre"
                            | "une"
                            | "when"
                            | "our"
                            | "we"
                            | "this"
                            | "le"
                            | "la"
                            | "on"
                            | "en"
                            | "un"
                    )
            });
        let owner = asks(&["owns", "owner", "propriétaire", "appartient"])
            && words.windows(3).any(|p| {
                matches!(p[0].as_str(), "belongs" | "belonging" | "belong") && p[1] == "to"
            })
            || asks(&["appartient", "propriétaire"]) && mentions(&["propriétaire", "appartient"]);
        if !owner
            && !agent
            && !mentions(&[
                "par",
                "by",
                "auteur",
                "author",
                "responsable",
                "owner",
                "assigned",
                "qui",
            ])
        {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use crate::terms;
    #[test]
    fn rejects_missing_attributes() {
        let ok = |q: &str, d: &str| super::supported(q, &terms(q), d, &terms(d));
        assert!(!ok(
            "Who signed the contract?",
            "The contract was sent to Berlin."
        ));
        assert!(ok("Qui signe le devis ?", "Ana signe le devis."));
        assert!(ok(
            "À qui confier le dossier ?",
            "Le dossier est confié à Nina."
        ));
        assert!(!ok(
            "Qui a confié le dossier ?",
            "Le dossier est confié à Nina."
        ));
        assert!(!ok("À qui envoyer le colis ?", "Le colis part à midi."));
        assert!(!ok("À qui envoyer le colis ?", "Le colis part à Paris."));
        assert!(!ok(
            "À qui confier le dossier de Nina ?",
            "Le dossier est confié à Nina."
        ));
        assert!(ok("Who owns the keys?", "The keys belong to Eva."));
        assert!(!ok("What date was the file saved?", "Kept for 30 days."));
        assert!(!ok("Quelle température ?", "Pièce de 15 mètres carrés."));
        assert!(!ok("What is the title?", "The show starts at noon."));
        assert!(!ok("Which chapter?", "There is a glossary."));
        assert!(ok("What delay?", "Delay of 200ms."));
        assert!(!ok("What delay?", "Retry is enabled."));
        assert!(!ok("Combien de participants ?", "Atelier du 8 mai 2026"));
        assert!(ok("How many guests?", "12 guests attended."));
        assert!(ok(
            "Combien de livres ?",
            "Les 4 nouveaux livres sont prêts."
        ));
        assert!(!ok("Combien de livres ?", "Livres livrés le 3 mars 2025."));
        assert!(!ok("How many musicians?", "In 2022 we moved to room 4."));
        assert!(!ok(
            "Which company installed the roof?",
            "The roof was repaired."
        ));
        assert!(!ok("Which brand?", "Use the spare part."));
        assert!(!ok("Which serial number?", "Label not printed."));
        assert!(!ok("What email address?", "Address is in the directory."));
        assert!(ok("What email address?", "Use test@example.invalid"));
        assert!(!ok("What is the fare?", "Line 32 leaves at noon."));
        assert!(!ok("What was the price?", "Quote in folder 45."));
        assert!(ok("Quel prix ?", "Devis de 45 euros."));
        assert!(!ok("How often did it run?", "Started in July."));
        assert!(!ok("Quel poids ?", "Longueur de 12 cm."));
    }
    #[test]
    fn does_not_require_boundary_year_for_ranges() {
        let q = super::constraints(&terms("before 2023-01-01"));
        assert!(crate::evidence::semantic_guard(&q, &terms("2022-10-28")));
        assert!(!crate::evidence::semantic_guard(
            &super::constraints(&terms("in 2023")),
            &terms("in 2022")
        ));
    }
}
