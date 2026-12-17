//! Isolated adaptation of the core Gemma pair tokenizer.
use std::collections::HashMap;
/// One `added_tokens` entry of a `tokenizer.json`: text matched verbatim
/// before the BPE runs. `lstrip` also swallows the whitespace before it.
#[derive(serde::Deserialize)]
struct AddedToken {
    content: String,
    id: u32,
    /// Matched on the normalised text rather than on the raw one.
    normalized: bool,
    lstrip: bool,
    rstrip: bool,
    single_word: bool,
}

/// The added tokens of a tokenizer, longest content first, so the first
/// hit at a position is the longest one.
struct AddedTokens {
    tokens: Vec<AddedToken>,
}

impl AddedTokens {
    fn new(mut tokens: Vec<AddedToken>) -> Result<Self, String> {
        if let Some(unsupported) = tokens
            .iter()
            .find(|token| token.rstrip || token.single_word)
        {
            return Err(format!(
                "added token {:?} uses rstrip or single_word, which this tokenizer does not implement",
                unsupported.content
            ));
        }
        tokens.retain(|token| !token.content.is_empty());
        tokens.sort_by_key(|token| std::cmp::Reverse(token.content.len()));
        Ok(Self { tokens })
    }

    fn id(&self, name: &str) -> Result<u32, String> {
        self.tokens
            .iter()
            .find(|token| token.content == name)
            .map(|token| token.id)
            .ok_or_else(|| format!("tokenizer.json has no {} token", name))
    }

    /// Cuts the added tokens of one class out of `text`, leftmost-longest:
    /// their ids go to `out`, the text between them to `plain`.
    fn cut(
        &self,
        text: &str,
        normalized: bool,
        out: &mut Vec<u32>,
        plain: impl Fn(&str, &mut Vec<u32>),
    ) {
        let mut plain_start = 0;
        let mut position = 0;
        while position < text.len() {
            let rest = &text[position..];
            let hit = self.tokens.iter().find(|token| {
                token.normalized == normalized && rest.starts_with(token.content.as_str())
            });
            match hit {
                Some(token) => {
                    let mut before = &text[plain_start..position];
                    if token.lstrip {
                        before = before.trim_end();
                    }
                    plain(before, out);
                    out.push(token.id);
                    position += token.content.len();
                    plain_start = position;
                }
                None => {
                    position += rest.chars().next().map_or(1, char::len_utf8);
                }
            }
        }
        plain(&text[plain_start..], out);
    }
}

// ─── SentencePiece-style BPE (Gemma family: mmBERT) ───

const METASPACE: char = '\u{2581}';

/// Gemma's tokenizer, which mmBERT reuses: added tokens cut out of the raw
/// text, spaces turned into `▁`, a split in front of every `▁`, then a
/// character-level BPE with an explicit merge list on each piece. A
/// character absent from the vocabulary falls back to its UTF-8 bytes
/// (`<0xE2>`…). Pair template `<bos> A <eos> B <eos>`.
/// Only used with the checked tokenizer snapshot.
pub struct SentencePieceBpe {
    vocab: HashMap<Box<str>, u32>,
    /// (left id, right id) → (merge rank, merged id).
    merges: rustc_hash::FxHashMap<(u32, u32), (u32, u32)>,
    /// `<0xNN>` token of each byte; the vocabulary has none for the few
    /// bytes that are tokens of their own (tab, newline).
    byte_ids: [Option<u32>; 256],
    unk_id: u32,
    added: AddedTokens,
    bos_id: u32,
    eos_id: u32,
}

impl SentencePieceBpe {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        #[derive(serde::Deserialize)]
        struct File {
            model: Model,
            added_tokens: Vec<AddedToken>,
        }
        #[derive(serde::Deserialize)]
        struct Model {
            vocab: HashMap<String, u32>,
            merges: Vec<(String, String)>,
            byte_fallback: bool,
        }

        let file: File = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if !file.model.byte_fallback {
            return Err(
                "tokenizer.json BPE model has no byte fallback, which this tokenizer relies on"
                    .into(),
            );
        }

        let added = AddedTokens::new(file.added_tokens)?;
        let bos_id = added.id("<bos>")?;
        let eos_id = added.id("<eos>")?;

        let id_of = |token: &str| -> Result<u32, String> {
            file.model
                .vocab
                .get(token)
                .copied()
                .ok_or_else(|| format!("token {:?} is missing from the vocab", token))
        };
        let unk_id = added.id("<unk>")?;
        let mut byte_ids = [None; 256];
        for (byte, slot) in byte_ids.iter_mut().enumerate() {
            *slot = file.model.vocab.get(&format!("<0x{:02X}>", byte)).copied();
        }
        let mut merges: rustc_hash::FxHashMap<(u32, u32), (u32, u32)> = Default::default();
        merges.reserve(file.model.merges.len());
        for (rank, (left, right)) in file.model.merges.iter().enumerate() {
            let merged = id_of(&format!("{}{}", left, right))?;
            // The first occurrence of a pair is the one that counts.
            merges
                .entry((id_of(left)?, id_of(right)?))
                .or_insert((rank as u32, merged));
        }
        let vocab = file
            .model
            .vocab
            .into_iter()
            .map(|(token, id)| (token.into_boxed_str(), id))
            .collect();

        Ok(Self {
            vocab,
            merges,
            byte_ids,
            unk_id,
            added,
            bos_id,
            eos_id,
        })
    }

    /// BPE of one piece (`▁word`): its characters, then the merges in
    /// rank order until none applies.
    fn encode_piece(&self, piece: &str, out: &mut Vec<u32>) {
        let mut symbols: Vec<u32> = Vec::with_capacity(piece.len());
        let mut buffer = [0u8; 4];
        for ch in piece.chars() {
            let text = ch.encode_utf8(&mut buffer);
            match self.vocab.get(&*text) {
                Some(&id) => symbols.push(id),
                None => {
                    let bytes: Option<Vec<u32>> = text
                        .bytes()
                        .map(|byte| self.byte_ids[byte as usize])
                        .collect();
                    match bytes {
                        Some(bytes) => symbols.extend(bytes),
                        // Consecutive unknowns are fused into one.
                        None if symbols.last() == Some(&self.unk_id) => {}
                        None => symbols.push(self.unk_id),
                    }
                }
            }
        }
        loop {
            let best = symbols
                .windows(2)
                .filter_map(|pair| {
                    self.merges
                        .get(&(pair[0], pair[1]))
                        .map(|merge| (*merge, (pair[0], pair[1])))
                })
                .min_by_key(|((rank, _), _)| *rank);
            let Some(((_, merged), (left, right))) = best else {
                break;
            };
            let mut write = 0;
            let mut read = 0;
            while read < symbols.len() {
                if read + 1 < symbols.len() && symbols[read] == left && symbols[read + 1] == right {
                    symbols[write] = merged;
                    read += 2;
                } else {
                    symbols[write] = symbols[read];
                    read += 1;
                }
                write += 1;
            }
            symbols.truncate(write);
        }
        out.extend(symbols);
    }

    /// One stretch of text between added tokens: spaces become `▁`, a `▁`
    /// is put in front when there is none, and every `▁` starts a piece.
    fn encode_plain(&self, text: &str, out: &mut Vec<u32>) {
        if text.is_empty() {
            return;
        }
        let mut normalized = String::with_capacity(text.len() + METASPACE.len_utf8());
        if !text.starts_with([' ', METASPACE]) {
            normalized.push(METASPACE);
        }
        normalized.extend(
            text.chars()
                .map(|ch| if ch == ' ' { METASPACE } else { ch }),
        );
        let mut piece_start = 0;
        for (offset, ch) in normalized.char_indices() {
            if ch == METASPACE && offset > piece_start {
                self.encode_piece(&normalized[piece_start..offset], out);
                piece_start = offset;
            }
        }
        self.encode_piece(&normalized[piece_start..], out);
    }

    fn encode_body(&self, text: &str, out: &mut Vec<u32>) {
        self.added
            .cut(text, false, out, |plain, out| self.encode_plain(plain, out));
    }

    /// Cross-encoder input `<bos> query <eos> document <eos>`, the
    /// document truncated so the whole sequence fits in `max_tokens`.
    pub fn encode_pair(&self, query: &str, document: &str, max_tokens: usize) -> Vec<u32> {
        self.finish_pair(self.query_prefix(query), document, max_tokens)
    }

    fn query_prefix(&self, query: &str) -> Vec<u32> {
        let mut ids = vec![self.bos_id];
        self.encode_body(query, &mut ids);
        ids.push(self.eos_id);
        ids
    }

    fn finish_pair(&self, mut ids: Vec<u32>, document: &str, max_tokens: usize) -> Vec<u32> {
        ids.truncate(max_tokens.saturating_sub(2));
        if let Some(last) = ids.last_mut() {
            *last = self.eos_id;
        }
        let document_start = ids.len();
        self.encode_body(document, &mut ids);
        let document_budget = max_tokens.saturating_sub(document_start + 1);
        ids.truncate(document_start + document_budget);
        ids.push(self.eos_id);
        ids
    }
}
