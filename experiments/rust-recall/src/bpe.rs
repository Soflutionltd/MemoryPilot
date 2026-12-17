use std::collections::HashMap;

// ─── Byte-level BPE (jina-embeddings-v5 / EuroBERT / Llama-3 family) ───

/// GPT-2 `bytes_to_unicode` table, inverted: the printable stand-in
/// character used in `tokenizer.json` → the raw byte it represents.
fn byte_level_decoder() -> HashMap<char, u8> {
    let mut bytes: Vec<u32> = (b'!' as u32..=b'~' as u32)
        .chain(0xA1..=0xAC)
        .chain(0xAE..=0xFF)
        .collect();
    let mut chars: Vec<u32> = bytes.clone();
    let mut next = 0;
    for byte in 0..256u32 {
        if !bytes.contains(&byte) {
            bytes.push(byte);
            chars.push(256 + next);
            next += 1;
        }
    }
    bytes
        .iter()
        .zip(chars.iter())
        .filter_map(|(&byte, &ch)| char::from_u32(ch).map(|c| (c, byte as u8)))
        .collect()
}

/// Byte-level BPE driven by tiktoken's rank-based merge algorithm.
///
/// Valid for vocabularies exported from tiktoken-style tokenizers
/// (`ignore_merges: true`, ranks = ids), which is what EuroBERT — and
/// therefore jina-embeddings-v5 — ships. The regex pre-tokenizer pattern
/// is taken from the file, not hard-coded.
pub struct ByteLevelBpe {
    bpe: tiktoken_rs::CoreBPE,
    eos_id: u32,
}

impl ByteLevelBpe {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        #[derive(serde::Deserialize)]
        struct File {
            model: Model,
            added_tokens: Vec<Added>,
            pre_tokenizer: serde_json::Value,
        }
        #[derive(serde::Deserialize)]
        struct Model {
            vocab: HashMap<String, u32>,
        }
        #[derive(serde::Deserialize)]
        struct Added {
            content: String,
            id: u32,
        }
        let file: File = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let table = byte_level_decoder();
        let mut encoder: rustc_hash::FxHashMap<Vec<u8>, u32> = Default::default();
        encoder.reserve(file.model.vocab.len());
        for (token, id) in file.model.vocab {
            let mut bytes = Vec::with_capacity(token.len());
            for ch in token.chars() {
                let byte = table
                    .get(&ch)
                    .ok_or_else(|| format!("vocab token {:?} is not byte-level encoded", token))?;
                bytes.push(*byte);
            }
            encoder.insert(bytes, id);
        }

        let mut specials: rustc_hash::FxHashMap<String, u32> = Default::default();
        let mut eos_id = None;
        for added in file.added_tokens {
            if added.content == "<|end_of_text|>" {
                eos_id = Some(added.id);
            }
            specials.insert(added.content, added.id);
        }
        let eos_id = eos_id.ok_or("tokenizer.json has no <|end_of_text|> token")?;

        // pre_tokenizer.pretokenizers[0] is the `Split { Regex }` step;
        // the `ByteLevel` step that follows is what the byte table above
        // undoes.
        let pattern = file.pre_tokenizer["pretokenizers"][0]["pattern"]["Regex"]
            .as_str()
            .ok_or("tokenizer.json pre_tokenizer has no Split regex")?;
        let bpe = tiktoken_rs::CoreBPE::new(encoder, specials, pattern)
            .map_err(|error| format!("BPE init: {}", error))?;
        Ok(Self { bpe, eos_id })
    }

    /// `text` → ids, then `<|end_of_text|>`, truncated so the whole
    /// sequence is at most `max_tokens` long. The EOS token always
    /// survives truncation: it is the position the model pools.
    pub fn encode(&self, text: &str, max_tokens: usize) -> Vec<u32> {
        let mut ids = self.bpe.encode_ordinary(text);
        ids.truncate(max_tokens.saturating_sub(1));
        ids.push(self.eos_id);
        ids
    }
}
