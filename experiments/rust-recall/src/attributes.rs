//! Evidence for the requested value, separate from topical relevance.
use crate::timeline;

// Conservative bilingual value types. Only applied to a question's
// requested attribute, never to incidental mentions further in the question.
const FUNCTION_WORDS:&str="the is was est était la le les de du des of type kind sort genre sorte specific exact précis précise maximum minimum";
const ATTRIBUTES:&[(&str,&str)]=&[
    ("country pays nation", "country nation pays france germany spain italy canada belgique suisse allemagne espagne italie switzerland belgium japan japon portugal"),
    ("algorithm algorithme hashing hachage cipher encryption chiffrement","sha sha1 sha256 sha512 hmac aes blake3 rsa ed25519 argon2 bcrypt chacha20"),
    ("size taille capacity capacité","bytes octets kb ko kib mib mio gb go mb mo tb gib cm mm small medium large"),
    ("flour farine","flour farine rye seigle wheat blé spelt épeautre"),
    ("fuel carburant","fuel carburant diesel essence petrol gasoline biodiesel hydrogène hydrogen"),
    ("oil huile","oil huile olive colza rapeseed"),
    ("battery batterie","battery batterie batteries piles pile lithium nimh"),
    ("cable câble","cable câble usb hdmi ethernet"),
];
fn any(words: &[String], values: &[&str]) -> bool {
    words.iter().any(|w| values.contains(&w.as_str()))
}
fn phrase(words: &[String], pair: [&str; 2]) -> bool {
    words.windows(2).any(|p| p == pair)
}
fn weekday(words: &[String]) -> bool {
    words.iter().any(|w| {
        matches!(
            w.trim_end_matches('s'),
            "monday"
                | "tuesday"
                | "wednesday"
                | "thursday"
                | "friday"
                | "saturday"
                | "sunday"
                | "lundi"
                | "mardi"
                | "mercredi"
                | "jeudi"
                | "vendredi"
                | "samedi"
                | "dimanche"
        )
    })
}

fn duration(words: &[String]) -> bool {
    if any(
        words,
        &[
            "overnight",
            "lendemain",
            "nuit",
            "instantanément",
            "immediately",
            "instant",
            "immediate",
            "immédiat",
        ],
    ) {
        return true;
    }
    words.iter().enumerate().any(|(i, w)| {
        if w.starts_with(|c: char| c.is_ascii_digit())
            && ["ms", "s", "min", "h"].iter().any(|unit| {
                w.strip_suffix(unit)
                    .is_some_and(|n| n.parse::<u32>().is_ok())
            })
        {
            return true;
        }
        if i == 0
            || !matches!(
                w.as_str(),
                "seconds"
                    | "secondes"
                    | "minutes"
                    | "hours"
                    | "heures"
                    | "days"
                    | "jours"
                    | "weeks"
                    | "semaines"
                    | "months"
                    | "mois"
                    | "years"
                    | "ans"
                    | "hour"
                    | "heure"
                    | "day"
                    | "jour"
                    | "minute"
                    | "second"
                    | "seconde"
                    | "ms"
            )
        {
            return false;
        }
        // A start time is not a duration.
        !(i >= 2 && matches!(words[i - 2].as_str(), "at" | "vers" | "from" | "dès"))
    })
}

pub fn asks_producer(q: &[String], words: &[String]) -> bool {
    let head = &q[..q.len().min(4)];
    any(
        head,
        &["service", "component", "composant", "process", "processus"],
    ) && any(
        q,
        &[
            "creates",
            "produces",
            "generates",
            "assigns",
            "génère",
            "crée",
        ],
    ) && any(
        words,
        &[
            "creates",
            "produces",
            "generates",
            "assigns",
            "génère",
            "crée",
            "attribue",
        ],
    ) && any(words, &["identifier", "identifiant"])
        && !any(words, &["not", "never", "jamais", "pas"])
}
pub fn supported(q: &[String], body: &str, words: &[String]) -> bool {
    let ask = |values: &[&str]| any(q, values);
    let mentions = |values: &[&str]| any(words, values);
    let pair = |a, b| phrase(q, [a, b]);
    if (pair("la", "banque")
        && !mentions(&["banque", "bank"])
        && mentions(&["virement"])
        && !mentions(&["via", "auprès", "chez"]))
        || (pair("how", "heavy")
            && !mentions(&[
                "kg",
                "g",
                "grams",
                "kilograms",
                "pounds",
                "lbs",
                "tons",
                "ounces",
                "tonnes",
                "light",
                "heavy",
            ]))
        || ((pair("tax", "rate") || (ask(&["taux"]) && ask(&["tva"])))
            && !(body.contains('%') || mentions(&["percent", "pourcent", "exempt", "exonéré"])))
        || (pair("which", "bank")
            && phrase(words, ["bank", "transfer"])
            && words.iter().filter(|w| *w == "bank").count() == 1
            && !mentions(&["via", "through", "with", "from"]))
        || (pair("quel", "architecte")
            && !mentions(&["architecte", "conçu", "dessiné", "conçue", "dessinée"]))
    {
        return false;
    }
    if (pair("code", "postal") || pair("postal", "code") || pair("zip", "code"))
        && !words
            .iter()
            .any(|w| matches!(w.len(), 5..=6) && w.bytes().all(|c| c.is_ascii_digit()))
        && !phrase(words, ["postal", "code"])
        && !phrase(words, ["code", "postal"])
    {
        return false;
    }
    if ask(&["phone", "téléphone", "mobile"])
        && ask(&["number", "numéro"])
        && !body
            .split(|c: char| !c.is_ascii_digit() && !"+() .-".contains(c))
            .any(|part| matches!(part.bytes().filter(u8::is_ascii_digit).count(), 7..=15))
    {
        return false;
    }
    if (pair("operating", "system") || ask(&["os", "exploitation"]) && ask(&["système", "os"]))
        && !mentions(&[
            "windows",
            "linux",
            "macos",
            "android",
            "ios",
            "ubuntu",
            "debian",
            "freebsd",
            "unix",
            "fedora",
            "chromeos",
            "openbsd",
            "netbsd",
            "solaris",
            "aix",
            "archlinux",
            "watchos",
            "ipados",
        ])
        && !words
            .windows(2)
            .any(|p| p[0] == "os" && !q.contains(&p[1]) || p[1] == "os" && !q.contains(&p[0]))
        && !phrase(words, ["operating", "system"])
        && !phrase(words, ["système", "exploitation"])
    {
        return false;
    }
    if pair("how", "large")
        && ask(&[
            "archive", "backup", "file", "database", "download", "log", "logs",
        ])
        && !mentions(&[
            "bytes",
            "kb",
            "mb",
            "gb",
            "tb",
            "kib",
            "mib",
            "gib",
            "tib",
            "kilobytes",
            "megabytes",
            "gigabytes",
            "terabytes",
        ])
    {
        return false;
    }
    if q.first().is_some_and(|w| w == "who" || w == "qui")
        && ask(&["commissioned", "commandité", "commanditée"])
        && !mentions(&["commissioned", "commandité", "commanditée", "ordered"])
    {
        return false;
    }
    if ask(&["étage", "floor", "storey"])
        && !mentions(&[
            "étage",
            "floor",
            "storey",
            "mezzanine",
            "ground",
            "basement",
            "rez",
        ])
    {
        return false;
    }
    // A base price cannot establish a different product or a special rate.
    if ask(&["prix", "tarif", "cost", "price", "fare", "fee"]) || pair("how", "much") {
        for qualifiers in [
            &["lost", "replacement", "perte", "remplacement", "perdu"][..],
            &["return", "roundtrip", "retour"][..],
            &["enfant", "enfants", "child", "children", "kids"][..],
            &["student", "étudiant", "étudiante"][..],
        ] {
            if ask(qualifiers) && !mentions(qualifiers) {
                return false;
            }
        }
        if pair("petit", "déjeuner")
            && !phrase(words, ["petit", "déjeuner"])
            && !mentions(&["breakfast"])
        {
            return false;
        }
    }
    if (q.windows(3).any(|p| p == ["combien", "de", "temps"])
        || pair("combien", "temps")
        || pair("how", "long")
        || ask(&[
            "minimum", "maximum", "min", "max", "average", "moyen", "moyenne",
        ]) && ask(&["duration", "durée", "latency", "latence", "delay", "délai"])
        || any(
            &q[..q.len().min(4)],
            &["duration", "durée", "latency", "latence", "delay", "délai"],
        ))
        && !duration(words)
    {
        return false;
    }
    if (pair("how", "far") || pair("quelle", "distance"))
        && !mentions(&[
            "km",
            "kilometres",
            "kilomètres",
            "miles",
            "meters",
            "metres",
            "mètres",
            "minutes",
            "heures",
            "hours",
            "blocks",
        ])
    {
        return false;
    }
    if (pair("jour", "précis")
        || pair("exact", "day")
        || pair("exact", "date")
        || pair("date", "exacte"))
        && !timeline::exact(words)
    {
        return false;
    }
    if ask(&[
        "reference",
        "référence",
        "serial",
        "identifier",
        "identifiant",
        "postcode",
        "immatriculation",
        "isbn",
    ]) && !asks_producer(q, words)
        && !words.iter().any(|w| {
            w.len() >= 3
                && !q.contains(w)
                && w.bytes().any(|c| c.is_ascii_digit())
                && !matches!(w.parse::<u32>(), Ok(1900..=2100))
        })
    {
        return false;
    }
    if (pair("number", "of") || pair("nombre", "de"))
        && !q
            .windows(3)
            .filter(|p| p[..2] == ["number", "of"] || p[..2] == ["nombre", "de"])
            .any(|p| {
                words.windows(2).any(|span| {
                    span[0].parse::<u64>().is_ok()
                        && span[1].trim_end_matches('s') == p[2].trim_end_matches('s')
                })
            })
    {
        return false;
    }
    // A unit must correspond to the requested dimension. A retention
    // period is not a storage quota, nor is an address a measurement.
    let numeric = words
        .iter()
        .any(|w| w.bytes().any(|c| c.is_ascii_digit()) && !q.contains(w));
    if (ask(&[
        "quantité",
        "quantity",
        "amount",
        "diameter",
        "diamètre",
        "radius",
        "rayon",
        "profondeur",
        "depth",
        "hauteur",
        "height",
        "width",
        "largeur",
        "longueur",
    ]) || pair("how", "much"))
        && !numeric
        && !mentions(&[
            "half", "quarter", "moitié", "quart", "free", "gratuit", "none", "aucun", "double",
            "twice", "one", "two", "three", "deux", "trois",
        ])
    {
        return false;
    }
    if (pair("storage", "space") || pair("espace", "stockage") || ask(&["quota"]))
        && !mentions(&[
            "bytes",
            "octets",
            "ko",
            "kb",
            "mb",
            "mib",
            "mo",
            "go",
            "gb",
            "gib",
            "to",
            "tb",
            "tib",
            "unlimited",
            "illimité",
        ])
    {
        return false;
    }
    if ask(&["street", "rue", "avenue", "boulevard"])
        && !mentions(&[
            "street",
            "rue",
            "avenue",
            "boulevard",
            "lane",
            "road",
            "drive",
            "st",
            "rd",
            "route",
            "place",
            "impasse",
            "allée",
            "chemin",
        ])
    {
        return false;
    }
    if ask(&["weekday"]) && !weekday(words) {
        return false;
    }
    if (pair("quel", "jour") || pair("which", "day") || pair("what", "day"))
        && !timeline::exact(words)
        && !weekday(words)
        && !mentions(&[
            "tomorrow",
            "yesterday",
            "today",
            "hier",
            "demain",
            "aujourd",
            "lendemain",
        ])
    {
        return false;
    }
    if (ask(&["time", "heure", "horaire"]) || pair("when", "does"))
        && ask(&[
            "finish", "end", "close", "ends", "closes", "termine", "finit", "ferme", "fin",
        ])
        && !mentions(&[
            "until", "till", "to", "ends", "end", "finish", "finishes", "closes", "close",
            "closing", "fin", "ferme", "termine", "finit", "jusqu",
        ])
    {
        return false;
    }
    if (pair("took", "over") || pair("taken", "over") || pair("pris", "relais"))
        && !mentions(&[
            "took",
            "taken",
            "replaced",
            "successor",
            "assumed",
            "inherited",
            "repris",
            "relais",
            "remplacé",
        ])
    {
        return false;
    }
    // A transfer, purchase or mention of a work is not evidence of its creator.
    if ask(&["painted", "peint", "peinte", "painter", "peintre"])
        && !mentions(&[
            "painted", "peint", "peinte", "painter", "peintre", "artist", "artiste",
        ])
    {
        return false;
    }
    if q.first()
        .is_some_and(|s| matches!(s.as_str(), "who" | "qui"))
        && ask(&["autorisé", "autorisée", "authorized", "authorised"])
        && !mentions(&[
            "autorisé",
            "autorisée",
            "approved",
            "approuvé",
            "validé",
            "authorized",
            "authorised",
            "permission",
            "accord",
        ])
    {
        return false;
    }
    let question = q.iter().position(|w| {
        matches!(
            w.as_str(),
            "which" | "what" | "quel" | "quelle" | "quels" | "quelles"
        )
    });
    if let Some(start) = question {
        let mut subject = q[start + 1..].iter().map(String::as_str);
        if let Some(head) =
            subject.find(|w| !FUNCTION_WORDS.split_whitespace().any(|marker| marker == *w))
        {
            // A topical match is insufficient for a missing measurement,
            // instrument, storage location or named supplier.
            let new_value = body.split(|c: char| !c.is_alphanumeric()).any(|w| {
                w.len() >= 3
                    && !q.contains(&w.to_lowercase())
                    && (w.chars().any(|c| c.is_ascii_digit())
                        || w.chars().skip(1).any(char::is_uppercase))
            });
            let has_value = match head {
                "resolution" | "résolution"
                    if ask(&[
                        "image", "preview", "previews", "pixel", "pixels", "video", "vidéo",
                        "aperçu", "photo", "écran", "screen",
                    ]) =>
                {
                    words
                        .iter()
                        .any(|w| w.bytes().any(|c| c.is_ascii_digit()) && !q.contains(w))
                        || mentions(&["hd", "uhd", "vga", "qhd"])
                }
                "file" | "fichier" if ask(&["format"]) => mentions(&[
                    "json", "csv", "xml", "yaml", "xlsx", "tsv", "pdf", "parquet", "html", "zip",
                    "txt", "png", "jpeg", "svg", "format",
                ]),
                "file" | "fichier" => {
                    mentions(&[
                        "file",
                        "fichier",
                        "filename",
                        "path",
                        "chemin",
                        "directory",
                        "dossier",
                    ]) || body.split_whitespace().any(|token| {
                        token.contains('/')
                            || token
                                .trim_end_matches(['.', ','])
                                .split_once('.')
                                .is_some_and(|(stem, ext)| {
                                    !stem.is_empty() && ext.chars().any(char::is_alphabetic)
                                })
                    })
                }
                "provider" | "prestataire" | "fournisseur" | "vendor" => {
                    new_value
                        || mentions(&[
                            "provider",
                            "prestataire",
                            "fournisseur",
                            "vendor",
                            "hosted",
                            "hébergé",
                            "via",
                            "smtp",
                        ])
                }
                "device" | "appareil" | "scanner" | "scanneur" | "camera" | "caméra"
                | "imprimante" | "printer" => {
                    new_value
                        || mentions(&[
                            "device",
                            "appareil",
                            "scanner",
                            "scanneur",
                            "camera",
                            "caméra",
                            "imprimante",
                            "printer",
                            "model",
                            "modèle",
                        ])
                }
                "quantité" | "quantity" | "amount"
                    if q.get(start + 2).is_some_and(|w| {
                        matches!(w.as_str(), "of" | "de")
                            || head == "quantité"
                                && !matches!(w.as_str(), "est" | "faut" | "doit" | "devrait")
                    }) =>
                {
                    let substance = q.get(start + 2..).and_then(|tail| {
                        tail.iter().find(|w| {
                            !matches!(w.as_str(), "de" | "of" | "des" | "la" | "le" | "the")
                        })
                    });
                    let storage = substance.is_some_and(|w| {
                        matches!(w.as_str(), "données" | "data" | "mémoire" | "memory")
                    }) && words.windows(2).any(|p| {
                        p[0].parse::<usize>().is_ok()
                            && any(
                                &p[1..],
                                &[
                                    "octets", "bytes", "kio", "mio", "gio", "kb", "ko", "mb", "mo",
                                    "gb", "go", "kib", "mib", "gib",
                                ],
                            )
                    });
                    storage
                        || substance.is_some_and(|w| words.contains(w))
                        || mentions(&[
                            "ml", "cl", "litres", "liters", "liter", "litre", "cup", "cups",
                            "grammes", "grams", "kg", "gallons",
                        ])
                }
                _ => true,
            };
            if !has_value {
                return false;
            }
            for &(roles, clues) in ATTRIBUTES {
                if roles.split_whitespace().any(|role| role == head)
                    && !clues
                        .split_whitespace()
                        .any(|clue| words.iter().any(|w| w == clue))
                {
                    return false;
                }
            }
            if matches!(head, "size" | "taille")
                && ask(&["part", "chunk", "block", "segment", "bloc", "partie"])
            {
                // Keep measurements within the same clause as their unit of scope.
                return body.split(['.', ';', '!', '?', '\n']).any(|sentence| {
                    let clause = crate::terms(sentence);
                    any(
                        &clause,
                        &[
                            "part", "parts", "chunk", "chunks", "block", "segment", "bloc",
                            "partie", "each", "chaque", "per", "par",
                        ],
                    ) && clause.iter().any(|w| w.bytes().any(|c| c.is_ascii_digit()))
                });
            }
        }
    }
    if q.first()
        .is_some_and(|w| matches!(w.as_str(), "who" | "qui"))
    {
        // The subject pronoun alone cannot identify a person.
        let named = body.split(|c: char| !c.is_alphabetic()).any(|w| {
            let lower = w.to_lowercase();
            w.chars().count() > 1
                && w.starts_with(char::is_uppercase)
                && !q.contains(&lower)
                && !matches!(
                    lower.as_str(),
                    "the"
                        | "we"
                        | "it"
                        | "they"
                        | "nous"
                        | "on"
                        | "le"
                        | "la"
                        | "en"
                        | "les"
                        | "un"
                        | "une"
                        | "des"
                        | "this"
                        | "our"
                        | "notre"
                        | "pour"
                        | "sur"
                        | "avec"
                        | "for"
                        | "with"
                        | "from"
                        | "after"
                        | "leur"
                        | "il"
                        | "elle"
                        | "ils"
                        | "elles"
                )
        });
        if !named && !crate::proof::named_actor(q, body) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use crate::terms;
    fn ok(q: &str, d: &str) -> bool {
        super::supported(&terms(q), d, &terms(d))
    }
    #[test]
    fn rejects_other_numbers_and_unrelated_technical_details() {
        assert!(!ok(
            "Quel est le code postal du village ?",
            "Le village a été fondé en 1987."
        ));
        assert!(ok(
            "Which operating system is used?",
            "The workstation runs OpenBSD."
        ));
        assert!(!ok(
            "Quel est le numéro de téléphone du restaurant ?",
            "Réponse sous 48 heures."
        ));
        assert!(!ok(
            "Which operating system is used?",
            "The database listens on port 5000."
        ));
        assert!(!ok("How large is the file?", "It is retained for 7 days."));
        assert!(ok(
            "Which operating system is used?",
            "The computer runs Linux."
        ));
    }
    #[test]
    fn requires_the_requested_rate_and_location_detail() {
        assert!(!ok(
            "What is the student price?",
            "A ticket costs 20 dollars."
        ));
        assert!(!ok(
            "À quel étage se trouve le bureau ?",
            "Le bureau est à Lyon."
        ));
        assert!(ok(
            "What is the student price?",
            "The student price is 10 dollars."
        ));
    }
    #[test]
    fn rejects_missing_values_without_rejecting_specific_answers() {
        for (q, missing, present) in [
            (
                "Which file holds the export?",
                "The export runs nightly.",
                "Stored in export.csv.",
            ),
            (
                "What resolution is the screen?",
                "A compact high resolution screen.",
                "The panel is 1920x1080.",
            ),
            (
                "Quelle quantité de lait ?",
                "Trois cuillères de cacao.",
                "Ajouter 20 cl de lait.",
            ),
            (
                "Which printer is used?",
                "We printed two copies.",
                "We use the MX200.",
            ),
        ] {
            assert!(!ok(q, missing));
            assert!(ok(q, present));
        }
    }
    #[test]
    fn distinguishes_adjacent_quantities() {
        assert!(!ok("How long is the concert?", "Starts at 15:30."));
        assert!(ok("Combien de temps ?", "Pendant deux heures."));
        assert!(!ok(
            "Combien de temps dure la séance ?",
            "La séance commence à 18:30."
        ));
        assert!(ok("Combien de temps ?", "Soak overnight."));
        assert!(!ok(
            "What is the number of seats?",
            "Room 21 opens tomorrow."
        ));
        assert!(ok("What is the number of seats?", "There are 30 seats."));
        assert!(!ok(
            "What size for each part?",
            "Total limit is 12 MiB. Parts are optional."
        ));
        assert!(ok("What size for each part?", "Each part is 3 MiB."));
        assert!(!ok("Quel jour précis ?", "En avril 2025"));
        assert!(ok("Quel jour précis ?", "Le 1er avril 2025"));
    }
    #[test]
    fn quantities_and_end_times_need_their_own_values() {
        assert!(!ok(
            "What time does the store close?",
            "The store opens at 9 am."
        ));
        assert!(ok("What time does the store close?", "Open until 8 pm."));
        assert!(!ok(
            "Which day was the exhibition?",
            "The exhibition took place in March."
        ));
        assert!(ok("Quel jour ?", "Every Thursday."));
        assert!(!ok(
            "What storage space?",
            "We keep everything for 60 days."
        ));
        assert!(!ok("Quelle largeur ?", "La table est en bambou."));
        assert!(ok("Quel matériau ?", "La table est en bambou."));
    }
    #[test]
    fn requires_attribute_evidence() {
        assert!(ok(
            "Which algorithm is configured?",
            "The service uses SHA-256."
        ));
        assert!(!ok(
            "Which algorithm is configured?",
            "The service signs all events."
        ));
        assert!(!ok(
            "Qui a autorisé ce paiement ?",
            "Nous avons autorisé ce paiement."
        ));
        assert!(ok(
            "Qui a autorisé ce paiement ?",
            "Le paiement est validé par Léa."
        ));
    }
}
