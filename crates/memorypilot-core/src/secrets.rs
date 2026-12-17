//! Secret redaction for text stored as said (conversations, hook
//! transcripts). One filter: known credential formats, private key
//! blocks, passwords in URIs, values after a password or token name,
//! bearer tokens, IBANs and long random tokens, and the values listed as
//! known secrets (SHA-256 prints only) whatever they look like.
//!
//! Each value becomes `[secret masked: <kind> <print>]`, the print being
//! the first 4 hex digits of its SHA-256: two mentions of the same secret
//! stay recognisable without revealing it. Masks already in the text are
//! left alone, so redacting twice changes nothing. Masks written before
//! v4.16.2 read `[secret masqué : <kind> <print>]` and are recognised too.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

include!("secrets/filter.rs");

static KNOWN: RwLock<Option<Arc<KnownSecrets>>> = RwLock::new(None);
/// What the known secrets were last loaded from, and how many stored
/// credentials could not be read then.
#[derive(Default)]
struct Loaded {
    signature: Option<String>,
    unreadable: usize,
    at: Option<std::time::Instant>,
}

static LOADED: Mutex<Loaded> = Mutex::new(Loaded { signature: None, unreadable: 0, at: None });
/// A vault that could not be read is tried again, but not at every call.
const UNREADABLE_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

/// Replaces the known secrets used by `redact` and `findings`.
pub fn set_known_secrets(known: KnownSecrets) {
    if let Ok(mut slot) = KNOWN.write() {
        *slot = Some(Arc::new(known));
    }
}

fn known_secrets() -> Option<Arc<KnownSecrets>> {
    KNOWN.read().ok().and_then(|slot| slot.clone())
}

/// Loads the known secrets if they were never loaded or if their sources
/// changed since (a credential stored, a print added): a server that runs
/// for days would otherwise index in clear a value saved after it started.
pub fn ensure_known_secrets() {
    let signature = sources_signature(known_secrets_path().as_deref(), memory_db_path().as_deref());
    {
        let Ok(loaded) = LOADED.lock() else { return };
        let current = loaded.signature.as_deref() == Some(signature.as_str());
        let waiting = loaded.unreadable > 0 && loaded.at.is_some_and(|at| at.elapsed() < UNREADABLE_RETRY);
        if current && (loaded.unreadable == 0 || waiting) {
            return;
        }
    }
    reload_known_secrets();
}

/// Loads the known secrets again from both sources: the prints file and
/// the credentials of memory.db. Returns how many prints are held.
pub fn reload_known_secrets() -> usize {
    let file = known_secrets_path();
    let memory_db = memory_db_path();
    let signature = sources_signature(file.as_deref(), memory_db.as_deref());
    let (known, unreadable) = load_known_secrets_from(file.as_deref(), memory_db.as_deref());
    let count = known.len();
    set_known_secrets(known);
    if let Ok(mut loaded) = LOADED.lock() {
        *loaded = Loaded { signature: Some(signature), unreadable, at: Some(std::time::Instant::now()) };
    }
    count
}

/// Stored credentials whose value could not be read at the last load (vault
/// key out of reach, database unreadable): values the filter does not know.
/// Nothing may be indexed while there are some.
pub fn unreadable_credentials() -> usize {
    // A lock that cannot be read says nothing: taken as unreadable.
    LOADED.lock().map(|loaded| loaded.unreadable).unwrap_or(usize::MAX)
}

/// Changes whenever a print is added or a credential stored, changed or
/// removed. Carries no value.
fn sources_signature(file: Option<&Path>, memory_db: Option<&Path>) -> String {
    let stamp = |path: Option<&Path>| -> String {
        path.and_then(|path| std::fs::metadata(path).ok())
            .map(|meta| {
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|since| since.as_nanos())
                    .unwrap_or(0);
                format!("{}:{}", meta.len(), modified)
            })
            .unwrap_or_else(|| "absent".into())
    };
    let credentials = memory_db
        .filter(|db| db.exists())
        .map(|db| match crate::db::credentials_signature(db) {
            Ok((stored, changed)) => format!("{}:{}", stored, changed),
            Err(error) => format!("unreadable:{}", error),
        })
        .unwrap_or_else(|| "absent".into());
    format!("{}|{}", stamp(file), credentials)
}

/// The known secrets of both sources, and how many stored credentials could
/// not be read (all of them when the database itself cannot be).
pub fn load_known_secrets_from(file: Option<&Path>, memory_db: Option<&Path>) -> (KnownSecrets, usize) {
    let mut known = KnownSecrets::default();
    if let Some(file) = file {
        known.read_file(file);
    }
    let mut unreadable = 0;
    if let Some(db) = memory_db.filter(|db| db.exists()) {
        let read = crate::db::credentials_signature(db)
            .and_then(|(stored, _)| crate::db::credential_clear_texts(db).map(|texts| (stored, texts)));
        match read {
            Ok((stored, texts)) => {
                unreadable = stored.saturating_sub(texts.len());
                known.insert_credential_texts(&texts);
            }
            Err(error) => {
                eprintln!("[MemoryPilot] stored credentials not read ({}): their values are not known to the secret filter", error);
                unreadable = 1;
            }
        }
    }
    (known, unreadable)
}

/// The folder of conversations.db / memory.db (`MEMORYPILOT_CONVERSATIONS_DB`,
/// then `MEMORYPILOT_DB`, else ~/.MemoryPilot).
pub fn known_secrets_path() -> Option<PathBuf> {
    // Next to a database chosen by environment variable (tests), else config/.
    match crate::layout::beside_db_or(crate::layout::Area::Config) {
        Some(dir) if std::env::var_os("MEMORYPILOT_DB").is_some() || std::env::var_os("MEMORYPILOT_CONVERSATIONS_DB").is_some() => {
            Some(dir.join(KNOWN_SECRETS_FILE))
        }
        _ => crate::layout::path(crate::layout::Area::Config, KNOWN_SECRETS_FILE),
    }
}

fn memory_db_path() -> Option<PathBuf> {
    crate::layout::memory_db()
}

/// Adds the print of `value` to the known secrets file (created 0600) and
/// returns its short print. The value itself is never written.
pub fn add_known_secret(value: &str, path: &Path) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("empty value: nothing added".into());
    }
    if value.contains(char::is_whitespace) {
        return Err("the value contains spaces: only single tokens can be recognised".into());
    }
    if value.chars().count() < KNOWN_MIN_CHARS {
        return Err(format!("value shorter than {} characters: too likely to appear by chance", KNOWN_MIN_CHARS));
    }
    let digest = Sha256::digest(value.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{:02x}", byte)).collect();
    let short = hex[..4].to_string();
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|error| format!("{}: {}", dir.display(), error))?;
    }
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    if !existing.lines().any(|line| line.trim().eq_ignore_ascii_case(&hex)) {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(path).map_err(|error| format!("{}: {}", path.display(), error))?;
        let separator = if existing.is_empty() || existing.ends_with('\n') { "" } else { "\n" };
        writeln!(file, "{}{}", separator, hex).map_err(|error| format!("{}: {}", path.display(), error))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("{}: {}", path.display(), error))?;
    }
    Ok(short)
}

/// The text with every secret value replaced by its mask.
pub fn redact(text: &str) -> Cow<'_, str> {
    match known_secrets() {
        Some(known) => redact_with(text, &known),
        None => redact_with(text, &KnownSecrets::default()),
    }
}

/// Secret values of the text, in order, without overlaps.
pub fn findings(text: &str) -> Vec<Finding> {
    match known_secrets() {
        Some(known) => findings_with(text, &known),
        None => findings_with(text, &KnownSecrets::default()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Deterministic fake key material: mixed case and digits, never a real value.
    pub(crate) fn fake(len: usize, seed: u64) -> String {
        const ALPHABET: &[u8] = b"aB3xY9kL2mN8pQ4rS7tU1vW5zA6bC0dEfGhJ";
        let mut state = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                ALPHABET[(state >> 33) as usize % ALPHABET.len()] as char
            })
            .collect()
    }

    /// A Supabase-shaped JWT with the given role and a fake signature.
    pub(crate) fn supabase_jwt(role: &str, seed: u64) -> String {
        use base64::Engine;
        let encode = |json: String| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
        format!(
            "{}.{}.{}",
            encode(r#"{"alg":"HS256","typ":"JWT"}"#.to_string()),
            encode(format!(r#"{{"iss":"supabase","ref":"{}","role":"{}","iat":1700000000}}"#, fake(20, seed).to_lowercase(), role)),
            fake(43, seed + 1)
        )
    }

    fn positives() -> Vec<(String, &'static str, String)> {
        let mut cases = Vec::new();
        let mut case = |template: &str, kind: &'static str, value: String| {
            cases.push((template.replace("{}", &value), kind, value));
        };
        case("PAT {} pour le CI", "github_pat", format!("github_pat_{}", fake(59, 1)));
        for (seed, prefix) in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"].iter().enumerate() {
            case("token: {}", "github_token", format!("{}{}", prefix, fake(36, seed as u64 + 2)));
        }
        case("export OPENAI_API_KEY={}", "openai", format!("sk-proj-{}", fake(48, 10)));
        case("clé {}.", "anthropic", format!("sk-ant-api03-{}", fake(80, 11)));
        case("STRIPE_SECRET_KEY={}", "stripe_secret", format!("sk_live_{}", fake(99, 12)));
        case("test {}", "stripe_secret", format!("sk_test_{}", fake(40, 13)));
        case("restricted {}", "stripe_secret", format!("rk_live_{}", fake(40, 14)));
        case("webhook {}", "stripe_webhook", format!("whsec_{}", fake(32, 15)));
        case("RESEND_API_KEY=\"{}\"", "resend", format!("re_{}", fake(32, 16)));
        case("Cloudflare: {}", "cloudflare", format!("cfut_{}", fake(40, 17)));
        case("gitlab {}", "gitlab", format!("glpat-{}", fake(20, 18)));
        case("//registry.npmjs.org/:_authToken={}", "npm", format!("npm_{}", fake(36, 19)));
        case("slack {}", "slack", format!("xoxb-1234567890-1234567890123-{}", fake(24, 20)));
        case("aws_access_key_id = {}", "aws", "AKIAQ7ZK3M9X2B5N8W4R".to_string());
        case("maps {}", "google_api", format!("AIza{}", fake(35, 21)));
        case("SUPABASE_SECRET_KEY={}", "supabase_secret", format!("sb_secret_{}", fake(32, 34)));
        case("**Anon Key** : `{}`", "jwt", supabase_jwt("service_role", 35));
        case(
            "cookie session={}; Path=/",
            "jwt",
            format!("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.{}", fake(43, 22)),
        );
        case("virement sur {} demain", "iban", "GB82WEST12345698765432".to_string());
        case("IBAN : {}.", "iban", "FR76 3000 6000 0112 3456 7890 189".to_string());
        case(
            "voici la clé\n{}\nfin",
            "private_key",
            format!(
                "-----BEGIN OPENSSH PRIVATE KEY-----\n{}\n{}\n{}\n-----END OPENSSH PRIVATE KEY-----",
                fake(64, 23),
                fake(64, 24),
                fake(20, 25)
            ),
        );
        case("password: {}", "password", "Hx9!kLm2pQ".to_string());
        case("le mot de passe est {}", "password", "Soleil2024".to_string());
        case("mdp={} pour le NAS", "password", "Tr0ub4dor#3".to_string());
        case(r#"{"user":"alice","password":"{}"}"#, "password", "Zq8$wV3nLp".to_string());
        case("DATABASE_URL=postgres://admin:{}@db.example.com:5432/app", "url_password", "S3cr3tPassw0rd".to_string());
        case("Authorization: Bearer {}", "bearer", fake(40, 26));
        case("long key {} here", "generic", fake(40, 27));
        case("csrf_token={}&next=/", "generic", fake(24, 28));
        case(r#"{"api_key": "{}"}"#, "generic", fake(28, 29));
        // Glued after `token=`, inside JSON quotes, after a newline or a JSON `\n` escape.
        case("token={}", "github_token", format!("ghp_{}", fake(36, 30)));
        case(r#"{"auth":"{}"}"#, "github_pat", format!("github_pat_{}", fake(40, 31)));
        case("premier\n{}", "github_token", format!("ghp_{}", fake(36, 32)));
        case(r#"{"text":"voici\n{}"}"#, "github_token", format!("ghp_{}", fake(36, 33)));
        cases
    }

    #[test]
    fn masks_every_kind_with_its_print() {
        for (text, kind, value) in positives() {
            let out = redact(&text);
            assert!(!out.contains(&value), "{} leaked in {}", kind, out);
            assert!(out.contains(&mask(kind, &value)), "expected {} in {}", mask(kind, &value), out);
            assert_eq!(redact(&out), out, "second pass changed {}", out);
        }
    }

    /// Notes and conversations stored before v4.16.2 hold French masks: they
    /// are read as masks, never masked again, and counted with the new ones.
    #[test]
    fn a_mask_written_before_the_english_one_is_still_a_mask() {
        let value = format!("github_pat_{}", fake(40, 40));
        let legacy = format!("Ancien jeton {}a1b2] et nouveau {}", LEGACY_MASK_OPEN, value);
        let out = redact(&legacy).into_owned();
        assert!(out.starts_with("Ancien jeton [secret masqué : a1b2] et nouveau [secret masked: github_pat "), "{}", out);
        assert_eq!(redact(&out), out, "neither mask is masked again");
        assert_eq!(mask_count(&out), 2);
        assert_eq!(last_mask_open(&out), out.find(MASK_OPEN));
        assert_eq!(last_mask_open("Ancien [secret masqué : x 1234]"), Some(7));
        assert_eq!(last_mask_open("sans masque"), None);
    }

    /// A mask opening that is not followed by a whole mask is plain text:
    /// it used to stand for a mask up to the next `]` (or the end), and
    /// whatever came after it was never redacted.
    #[test]
    fn a_false_mask_opening_does_not_shield_what_follows() {
        let value = format!("ghp_{}", fake(36, 50));
        for opening in [MASK_OPEN, LEGACY_MASK_OPEN] {
            for text in [
                format!("note {}oops\ntoken {}", opening, value),
                format!("note {}github_token zzzz] token {}", opening, value),
                format!("{}github_token a1b2 token {} ]", opening, value),
            ] {
                let out = redact(&text);
                assert!(!out.contains(&value), "leaked after a false opening: {}", out);
                assert!(out.contains(&mask("github_token", &value)), "{}", out);
            }
        }
        // A real mask stays one, the value after it is masked.
        let real = format!("{} then {}", mask("github_token", "old"), value);
        let out = redact(&real);
        assert!(out.starts_with(&mask("github_token", "old")) && !out.contains(&value), "{}", out);
    }

    #[test]
    fn mask_has_the_exact_format_and_a_stable_print() {
        let value = format!("github_pat_{}", fake(40, 40));
        let masked = mask("github_pat", &value);
        let print = &masked["[secret masked: github_pat ".len()..masked.len() - 1];
        assert!(masked.starts_with("[secret masked: github_pat ") && masked.ends_with(']'));
        assert_eq!(print.len(), 4);
        assert!(print.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        let first = redact(&format!("a {} b", value)).into_owned();
        let second = redact(&format!("token={}", value)).into_owned();
        assert!(first.contains(&masked) && second.contains(&masked));
        assert_ne!(mask("github_pat", &format!("github_pat_{}", fake(40, 41))), masked);
    }

    #[test]
    fn leaves_public_ids_and_ordinary_text_alone() {
        let image = format!("data:image/png;base64,{}", fake(400, 50));
        let stripe_public = format!("pk_live_{}", fake(99, 51));
        let clerk_public = format!("CLERK_PUBLISHABLE_KEY=pk_test_{}", fake(48, 52));
        let supabase_publishable = format!("PUBLIC_SUPABASE_KEY=`sb_publishable_{}`", fake(31, 53));
        let anon = format!("NEXT_PUBLIC_SUPABASE_ANON_KEY={}", supabase_jwt("anon", 54));
        let anon_token = format!("token: {} et Bearer {}", supabase_jwt("anon", 56), supabase_jwt("anon", 56));
        let truncated = format!("`{}...` (ta clé anon)", supabase_jwt("anon", 58).split('.').next().unwrap());
        let unsigned = supabase_jwt("anon", 60).rsplit_once('.').unwrap().0.to_string();
        let twilio = format!("Account SID : AC{} - api_key: AC{}", fake_hex("twilio"), fake_hex("twilio2"));
        let negatives = [
            "commit 3f9c2a1b7e4d8f0a6c5b9e2d1f3a7c8b9d0e1f2a puis a1b2c3d",
            "uuid 550e8400-e29b-41d4-a716-446655440000",
            "![logo](data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==)",
            &image,
            "Account ID Cloudflare a4b52d0892a12d1c1bbd8bf93c70c3f7",
            "App ID 1234567890, Team ID ABCDE12345, bundle com.example.prive",
            "Key ID 77ZLGAGK7W, Issuer ID 69a6de70-03db-47e3-e053-5b8c7c11a4d1",
            "aws_access_key_id = AKIAIOSFODNN7EXAMPLE",
            &stripe_public,
            &clerk_public,
            &supabase_publishable,
            &anon,
            &anon_token,
            &truncated,
            &unsigned,
            &twilio,
            "re_render et re_export, sk-learn (scikit-learn)",
            "/Users/antoinepinelli/Cursor/App/MemoryPilot/src/hooks.rs et ~/Cursor/App/Konta/apps/web",
            "https://docs.example.com/api/v2?page=3#auth postgres://localhost:5432/app git@github.com:Soflutionltd/MemoryPilot.git",
            "op://Soflution/Resend API Key/credential",
            "mot de passe oublié",
            "le mot de passe est dans 1Password",
            "password: required, Password reset link sent",
            "On garde Postgres pour la prod, le déploiement passe par launchctl kickstart.",
            "Le rapprochement est corrigé et testé : les virements Qonto passent par verifyMatch.",
            "let token = std::env::var(\"GITHUB_TOKEN\")?;",
            "fn login(password: &str, token: Option<String>) -> Result<(), Error> { if password == confirm { return Ok(()) } }",
            "pub struct Config { pub api_key: String, pub secret: Vec<u8> }",
            "const apiKey = process.env.RESEND_API_KEY;",
            "type Props = { token: string; password?: string };",
            "password: z.string().min(8),",
            "headers: { Authorization: `Bearer ${token}` }",
            "useInfiniteQueryWithPagination2Options test_redacts_github_pat_v2_in_JSON_payloads",
            "max_tokens: 4096, \"token_type\": \"Bearer\", token: 3600",
            "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
        ];
        for text in negatives {
            assert_eq!(redact(text), text);
        }
    }
    fn fake_hex(seed: &str) -> String {
        Sha256::digest(seed.as_bytes())[..16].iter().map(|byte| format!("{:02x}", byte)).collect()
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mp-secrets-{}-{}-{}", name, std::process::id(), uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn password_keeps_its_last_characters() {
        for value in ["Ab3xQ9k&!", "Zq8wV3nL;", "Tr0ub4dor#,", "Kp4!m&Zr2&!"] {
            for template in ["password: {} et la suite", "mdp={}", "le mot de passe est {}", "DB_PASSWORD={}"] {
                let text = template.replace("{}", value);
                let out = redact_with(&text, &KnownSecrets::default());
                assert_eq!(out, template.replace("{}", &mask("password", value)), "{}", text);
            }
        }
        let url = "https://example.com/login?user=a&password=Xy9!k&next=1";
        assert_eq!(
            redact(url),
            format!("https://example.com/login?user=a&password={}&next=1", mask("password", "Xy9!k"))
        );
        let listed = "Server=db;User Id=sa;Password=Abc123!x;Database=app";
        assert_eq!(redact(listed), format!("Server=db;User Id=sa;Password={};Database=app", mask("password", "Abc123!x")));
    }

    #[test]
    fn password_announced_in_a_sentence() {
        let cases = [
            ("le mot de passe est `Soleil2026@@`", "Soleil2026@@"),
            ("password is Hx9!kLm2", "Hx9!kLm2"),
            ("MDP : `abcdEFGH`", "abcdEFGH"),
            ("MDP `abcdEFGH` pour le NAS", "abcdEFGH"),
            ("le mot de passe est `soleilbleu`", "soleilbleu"),
            ("mot de passe : Rz7#pLq2", "Rz7#pLq2"),
            ("le mot de passe vaut \"Qw3rty!9\"", "Qw3rty!9"),
            ("**Mot de passe : Abc123!x**", "Abc123!x"),
        ];
        for (text, value) in cases {
            let out = redact_with(text, &KnownSecrets::default());
            assert!(!out.contains(value) && out.contains(&mask("password", value)), "{} -> {}", text, out);
        }
        let negatives = [
            "le mot de passe est dans 1Password",
            "password is required",
            "mot de passe oublié",
            "le mot de passe est oublié",
            "le mot de passe est requis",
            "le mot de passe est changé",
            "the password is wrong",
            r#"{"password": "Passwort", "forgotPassword": "Passwort vergessen?"}"#,
            "password: `string`",
            "let hash = bcrypt::hash(&password, 12)?;",
            "password = os.getenv(\"DB_PASSWORD\", \"\")",
            "password: z.string().min(8).max(64),",
            "`app.example.io/signup/set-password` → `app.example.io/signup/set-password`",
            "postgres://postgres.abcdef:[TON-PASSWORD]@aws-0-eu-west-3.pooler.supabase.com:5432/postgres",
            "**1Password est verrouillé.** L'onglet reste ouvert",
            "après MDP → `submit` auto",
            "Fallback `/etc/passwd` : `chemin/vers/fichier.txt`",
        ];
        for text in negatives {
            assert_eq!(redact_with(text, &KnownSecrets::default()), text);
        }
    }

    #[test]
    fn known_secret_from_the_prints_file() {
        let token = fake_hex("known-file");
        let text = format!("export BREVO_KEY_ID={} puis `{}`.", token, token);
        assert_eq!(redact_with(&text, &KnownSecrets::default()), text, "an unknown hex token stays");
        let dir = temp_dir("file");
        let file = dir.join(KNOWN_SECRETS_FILE);
        assert!(add_known_secret("", &file).is_err());
        assert!(add_known_secret(" \n", &file).is_err());
        assert!(!file.exists());
        let short = add_known_secret(&format!("{}\n", token), &file).unwrap();
        assert_eq!(add_known_secret(&token, &file).unwrap(), short);
        let content = std::fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].len() == 64 && lines[0].bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(lines[0].starts_with(&short) && !content.contains(&token));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let (known, unreadable) = load_known_secrets_from(Some(&file), None);
        assert_eq!(unreadable, 0);
        let masked = mask("known", &token);
        assert_eq!(masked.len(), mask("generic", &token).len() - "generic".len() + "known".len());
        assert_eq!(redact_with(&text, &known), format!("export BREVO_KEY_ID={} puis `{}`.", masked, masked));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn known_secret_from_a_credential() {
        let token = fake_hex("known-credential");
        let account = fake_hex("public-account");
        let dir = temp_dir("credential");
        let path = dir.join("memory.db");
        {
            let db = crate::db::Database::open_at(&path).unwrap();
            let content = format!("Cloudflare Account ID {} — jeton d'API {} (login admin@example.com)", account, token);
            let (stored, _) = db
                .add_memory(&crate::db::NewMemory { content: &content, kind: "credential", project: Some("test"), tags: &[], source: "test", importance: 3, expires_at: None, metadata: None, scope: &Default::default() })
                .unwrap();
            assert!(stored.content.starts_with(crate::db::SEAL_PREFIX));
        }
        let prints = dir.join(KNOWN_SECRETS_FILE);
        let before = sources_signature(Some(&prints), Some(&path));
        let (known, unreadable) = load_known_secrets_from(Some(&prints), Some(&path));
        assert_eq!(unreadable, 0);
        let text = format!("le token {} du compte {} (admin@example.com)", token, account);
        let out = redact_with(&text, &known);
        assert_eq!(out, format!("le token {} du compte {} (admin@example.com)", mask("known", &token), account));
        assert!(redact_with(&text, &KnownSecrets::default()).contains(&token));

        // A credential stored later changes what the secrets are loaded
        // from: a server already running loads them again.
        assert_eq!(sources_signature(Some(&prints), Some(&path)), before);
        let later = fake_hex("stored-later");
        {
            let db = crate::db::Database::open_at(&path).unwrap();
            db.add_memory(&crate::db::NewMemory { content: &format!("Clé de l'API de facturation {}", later), kind: "credential", project: Some("test"), tags: &[], source: "test", importance: 3, expires_at: None, metadata: None, scope: &Default::default() })
                .unwrap();
        }
        assert_ne!(sources_signature(Some(&prints), Some(&path)), before);
        let (known, unreadable) = load_known_secrets_from(Some(&prints), Some(&path));
        assert_eq!(unreadable, 0);
        assert!(!redact_with(&format!("clé {}", later), &known).contains(&later));

        // A credential whose value cannot be read back is counted: its
        // value is one the filter does not know.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("UPDATE memories SET metadata = '{}' WHERE kind = 'credential' AND content LIKE '%' AND rowid = (SELECT MAX(rowid) FROM memories WHERE kind = 'credential')", [])
            .unwrap();
        let (_, unreadable) = load_known_secrets_from(Some(&prints), Some(&path));
        assert_eq!(unreadable, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn credential_tokens_skip_public_values() {
        let mut known = KnownSecrets::default();
        let clear = "Prod DB postgres://admin:Pg5ecret!2026x@db.example.com:5432/app, host db.example.com:5432, \
                     user admin@example.com, client_id=Abc123DefGhi456, 2026-10-31T12:00:00Z";
        let account = fake_hex("account-id");
        let issuer = "69a6de70-03db-47e3-e053-5b8c7c11a4d1";
        let client_secret = format!("{}/{}=", fake(24, 90), fake(7, 91));
        let second = format!(
            "CLOUDFLARE_ACCOUNT_ID={} **Issuer** : {} AuthKey_77ZLGAGK7W.p8 NODE_ENV=production \
             550e8400-e29b-41d4-a716-446655440000 \
             https://app.example.com/projects/a93315ed/web/app1b2c3d4e5f6 CLIENT_SECRET={}",
            account, issuer, client_secret
        );
        let anon = supabase_jwt("anon", 92);
        let twilio = format!("AC{}", fake_hex("twilio-sid"));
        let publishable = format!("sb_publishable_{}", fake(31, 93));
        let third = format!("Cloudflare {} et {} Anon Key {} SID {} {}", account, issuer, anon, twilio, publishable);
        known.insert_credential_texts(&[clear, second.as_str(), third.as_str()]);
        assert!(known.contains("Pg5ecret!2026x"));
        assert!(known.contains(&client_secret));
        for public in [
            "db.example.com:5432",
            "admin@example.com",
            "Abc123DefGhi456",
            "2026-10-31T12:00:00Z",
            &account,
            issuer,
            "AuthKey_77ZLGAGK7W.p8",
            "NODE_ENV=production",
            "app1b2c3d4e5f6",
            "550e8400-e29b-41d4-a716-446655440000",
            &anon,
            &twilio,
            &publishable,
        ] {
            assert!(!known.contains(public), "{} taken as a secret", public);
        }
        // Symbols glued after a known part are masked with it.
        let mut known = KnownSecrets::default();
        known.insert("9182736450aZ");
        let out = redact_with("`9182736450aZ@&!` puis 9182736450aZ.", &known);
        assert_eq!(out, format!("`{}` puis {}.", mask("known", "9182736450aZ@&!"), mask("known", "9182736450aZ")));
    }
}
