//! Parallel native store. One private directory per trusted launcher scope.
//! redb is authoritative. Rebuild volatile lexical and dense indexes at open.
use super::*;
use std::io::{Seek, SeekFrom};
mod mcp;
use redb::{ReadableTable, ReadableTableMetadata};
use serde_json::Value;
use tantivy::schema::{Field, INDEXED};
use tantivy::{IndexWriter, Term};

const VECTORS: TableDefinition<u64, &[u8]> = TableDefinition::new("jina-int8-v1");
const STATE: TableDefinition<u64, (u64, bool)> = TableDefinition::new("revision-archive");
const HISTORY: TableDefinition<(u64, u64), (&str, bool)> = TableDefinition::new("versions");
const FILE: &str = "native-v1.redb";

fn private_file(path: &Path) -> Result<File> {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.create_new(true).read(true).write(true).open(path)?)
}

fn check_path(path: &Path) -> Result<()> {
    let dir = fs::symlink_metadata(path)?;
    if !dir.is_dir() {
        return Err("Expected private directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if dir.mode() & 0o077 != 0 {
            return Err("Expected private directory permissions".into());
        }
    }
    for file in [FILE, "ready"] {
        let meta = fs::symlink_metadata(path.join(file))?;
        if !meta.is_file() || meta.len() == 0 || (file == "ready" && meta.len() != 9) {
            return Err("Invalid native file".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() != 1 || meta.uid() != dir.uid() || meta.mode() & 0o077 != 0 {
                return Err("Unsafe native file".into());
            }
        }
    }
    if fs::read(path.join("ready"))? != b"native-v1" {
        return Err("Incomplete native storage".into());
    }
    Ok(())
}

fn database(path: &Path, new: bool) -> Result<Database> {
    let mut builder = Database::builder();
    builder.set_cache_size(32 * 1024 * 1024);
    if new {
        Ok(builder.create_file(private_file(&path.join(FILE))?)?)
    } else {
        check_path(path)?;
        Ok(builder.open(path.join(FILE))?)
    }
}

fn validate(text: &str, vector: &[u8]) -> Result<()> {
    if text.trim().is_empty()
        || text.len() > 65536
        || vector.len() != SIZE
        || !scale(vector).is_finite()
        || scale(vector) <= 0.
        || !vector[4..].iter().any(|b| *b != 0)
    {
        return Err("Invalid native record".into());
    }
    Ok(())
}

fn create(path: &Path, mut source: Option<&mut dyn Read>, count: usize) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    let db = database(path, true)?;
    let mut next = 1;
    loop {
        let tx = db.begin_write()?;
        {
            let mut docs = tx.open_table(TEXTS)?;
            let mut vectors = tx.open_table(VECTORS)?;
            tx.open_table(STATE)?;
            tx.open_table(HISTORY)?;
            let end = (next + 10000).min(count + 1);
            while next < end {
                let input = source.as_mut().ok_or("Missing source")?;
                let mut len = [0; 4];
                input.read_exact(&mut len)?;
                let len = u32::from_le_bytes(len) as usize;
                if !(1..=65536).contains(&len) {
                    return Err("Invalid text length".into());
                }
                let mut bytes = vec![0; len];
                input.read_exact(&mut bytes)?;
                let text = std::str::from_utf8(&bytes)?;
                let mut row = [0; SIZE];
                input.read_exact(&mut row)?;
                validate(text, &row)?;
                docs.insert(next as u64, text)?;
                vectors.insert(next as u64, &row[..])?;
                next += 1;
            }
        }
        tx.commit()?;
        if next > count {
            break;
        }
    }
    if let Some(input) = source {
        if input.read(&mut [0])? != 0 {
            return Err("Unexpected trailing records".into());
        }
    }
    drop(db);
    let mut ready = private_file(&path.join("ready"))?;
    ready.write_all(b"native-v1")?;
    ready.sync_all()?;
    Ok(())
}

struct Store {
    engine: Engine,
    writer: IndexWriter,
    key: Field,
    body: Field,
    count: u64,
    valid: bool,
    scratch: File,
}

impl Store {
    fn open(path: &Path) -> Result<Self> {
        let db = database(path, false)?;
        let mut schema = Schema::builder();
        let body = schema.add_text_field("body", TEXT);
        let key = schema.add_u64_field("key", FAST | INDEXED);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 64_000_000)?;
        let tx = db.begin_read()?;
        let docs = tx.open_table(TEXTS)?;
        let vectors = tx.open_table(VECTORS)?;
        let states = tx.open_table(STATE)?;
        tx.open_table(HISTORY)?;
        let count = docs.len()?;
        if vectors.len()? != count {
            return Err("Inconsistent vector count".into());
        }
        // Open independent readers, then unlink before writing any private bytes.
        let cache = path.join(format!(".vectors-{}", std::process::id()));
        let mut scratch = BufWriter::new(private_file(&cache)?);
        let parts = (0..4)
            .map(|_| File::open(&cache))
            .collect::<std::io::Result<Vec<_>>>()?;
        fs::remove_file(&cache)?;
        let mut position = 0usize;
        let mut archived = std::collections::BTreeSet::new();
        for entry in states.iter()? {
            let (id, state) = entry?;
            if !(1..=count).contains(&id.value()) || state.value().0 < 2 {
                return Err("Invalid revision state".into());
            }
            if state.value().1 {
                archived.insert(id.value() as usize - 1);
            }
        }
        for (entry, vec_entry) in docs.iter()?.zip(vectors.iter()?) {
            let (key_id, value) = entry?;
            let (vector_id, vector) = vec_entry?;
            let id = key_id.value();
            if id != position as u64 + 1 || id != vector_id.value() {
                return Err("Invalid native vector mapping".into());
            }
            validate(value.value(), vector.value())?;
            if !archived.contains(&position) {
                writer.add_document(doc!(body=>value.value(),key=>id))?;
            }
            scratch.write_all(vector.value())?;
            position += 1;
        }
        writer.commit()?;
        let scratch = scratch.into_inner()?;
        let matrix = semantic::Matrix::scratch(parts, position, archived);
        let engine = Engine {
            reader: index.reader()?,
            parser: QueryParser::for_index(&index, vec![body]),
            db,
            vectors: Vectors::Neural(matrix),
        };
        Ok(Self {
            engine,
            writer,
            key,
            body,
            count,
            valid: true,
            scratch,
        })
    }

    fn get(&self, id: u64, requested: Option<u64>) -> Result<Value> {
        let tx = self.engine.db.begin_read()?;
        let state = tx
            .open_table(STATE)?
            .get(id)?
            .map(|v| v.value())
            .unwrap_or((1, false));
        let rev = requested.unwrap_or(state.0);
        let (content, archived) = if rev == state.0 {
            (
                tx.open_table(TEXTS)?
                    .get(id)?
                    .ok_or("Unknown memory")?
                    .value()
                    .to_owned(),
                state.1,
            )
        } else {
            let history = tx.open_table(HISTORY)?;
            let found = history.get((id, rev))?.ok_or("Unknown revision")?;
            (found.value().0.to_owned(), found.value().1)
        };
        Ok(json!({"id":id.to_string(),"revision":rev,"archived":archived,"content":content}))
    }

    fn write(
        &mut self,
        existing: Option<(u64, u64)>,
        edit: Option<(&str, &[u8; SIZE])>,
        archive: bool,
    ) -> Result<Value> {
        if !self.valid {
            return Err("Reopen native store".into());
        }
        let tx = self.engine.db.begin_write()?;
        let (id, revision) = existing.unwrap_or((self.count + 1, 0));
        let (text, row) = {
            let mut docs = tx.open_table(TEXTS)?;
            let mut vectors = tx.open_table(VECTORS)?;
            let mut states = tx.open_table(STATE)?;
            if existing.is_some() {
                let previous = docs.get(id)?.ok_or("Unknown memory")?;
                let state = states.get(id)?.map(|v| v.value()).unwrap_or((1, false));
                if revision != state.0 {
                    return Err("Stale revision".into());
                }
                if edit.is_some() && state.1 {
                    return Err("Restore before editing".into());
                }
                if edit.is_none() && state.1 == archive {
                    return Err("Archive status unchanged".into());
                }
                tx.open_table(HISTORY)?
                    .insert((id, revision), (previous.value(), state.1))?;
                states.insert(id, (revision + 1, archive))?;
            }
            if let Some((text, vector)) = edit {
                validate(text, vector)?;
                docs.insert(id, text)?;
                vectors.insert(id, &vector[..])?;
                (text.to_owned(), *vector)
            } else {
                let text = docs.get(id)?.ok_or("Missing text")?.value().to_owned();
                let row = vectors
                    .get(id)?
                    .ok_or("Missing vector")?
                    .value()
                    .try_into()?;
                (text, row)
            }
        };
        self.valid = false;
        tx.commit().map_err(|error| {
            format!("Commit status uncertain for {id}. Reopen and check before retrying: {error}")
        })?;
        let refresh = (|| -> Result<()> {
            if existing.is_some() {
                self.writer.delete_term(Term::from_field_u64(self.key, id));
            }
            if !archive {
                self.writer
                    .add_document(doc!(self.body=>text,self.key=>id))?;
            }
            self.writer.commit()?;
            self.engine.reader.reload()?;
            let Vectors::Neural(matrix) = &mut self.engine.vectors else {
                return Err("Invalid native engine".into());
            };
            self.scratch.seek(SeekFrom::Start((id - 1) * SIZE as u64))?;
            self.scratch.write_all(&row)?;
            matrix.mark(id as usize - 1, archive);
            if existing.is_none() {
                self.count += 1;
            }
            Ok(())
        })();
        if let Err(error) = refresh {
            return Err(format!("Committed memory {id} revision {}. Reopen to rebuild the index. Do not retry: {error}",revision+1).into());
        }
        self.valid = true;
        Ok(json!({"id":id.to_string(),"revision":revision+1,"archived":archive}))
    }
}
struct Models {
    encoder: neural::Model,
    ranker: cross::Cross,
}
impl Models {
    fn load() -> Result<Self> {
        Ok(Self {
            encoder: neural::local()?,
            ranker: cross::Cross::local()?,
        })
    }
    fn search(&self, store: &Store, query: &str) -> Result<SearchOutcome> {
        if !store.valid || query.trim().is_empty() || query.len() > 4096 {
            return Err("Invalid search or stale index".into());
        }
        let vector = neural::quantize(&self.encoder.encode(&format!("Query: {query}"))?)?;
        store
            .engine
            .search(query, &vector, Some(&self.ranker), true)
    }
}

fn benchmark(store: &Store, start: Instant) -> Result<()> {
    let model = Models::load()?;
    let queries: Vec<String> = serde_json::from_slice(&fs::read("workload1000000.json")?)?;
    println!(
        "{}",
        json!({"startup_ms":start.elapsed().as_secs_f64()*1000.,"count":store.count})
    );
    for pass in 0..2 {
        for (index, query) in queries.iter().enumerate() {
            let timer = Instant::now();
            let found = model.search(store, query)?;
            println!(
                "{}",
                json!({"pass":pass,"index":index,"ms":timer.elapsed().as_secs_f64()*1000.,"top":found.top,"abstain":found.abstain,"refusal":found.refusal.map(Refusal::as_str),"support":found.support})
            );
        }
    }
    Ok(())
}
pub fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 2 {
        return Err(
            "Expected init, import-fixture, benchmark, audit-fixture or serve and a separate directory".into(),
        );
    }
    let path = Path::new(&args[1]);
    let start = Instant::now();
    match args[0].to_str() {
        Some("init") => create(path, None, 0),
        Some("import-fixture") => {
            neural::check_header()?;
            let mut input =
                BufReader::new(File::open("head.bin")?.chain(File::open("synthetic.bin")?));
            create(path, Some(&mut input), 1_000_000)
        }
        Some("serve") => mcp::serve(Store::open(path)?),
        Some("audit-fixture") => audit(path),
        Some("benchmark") => benchmark(&Store::open(path)?, start),
        _ => Err("Unknown native command".into()),
    }
}

fn audit(path: &Path) -> Result<()> {
    use sha2::{Digest, Sha256};
    let db = database(path, false)?;
    let tx = db.begin_read()?;
    let docs = tx.open_table(TEXTS)?;
    let vectors = tx.open_table(VECTORS)?;
    let mut source = BufReader::new(File::open("head.bin")?.chain(File::open("synthetic.bin")?));
    if docs.len()? != 1_000_000
        || vectors.len()? != docs.len()?
        || !tx.open_table(STATE)?.is_empty()?
        || !tx.open_table(HISTORY)?.is_empty()?
    {
        return Err("Expected an unmodified million-record fixture".into());
    }
    let mut texts = HashSet::with_capacity(1_000_000);
    let mut directions = HashSet::with_capacity(1_000_000);
    for (index, (doc, vector)) in docs.iter()?.zip(vectors.iter()?).enumerate() {
        let (id, body) = doc?;
        let (key, row) = vector?;
        let mut len = [0; 4];
        source.read_exact(&mut len)?;
        if id.value() != index as u64 + 1
            || id.value() != key.value()
            || u32::from_le_bytes(len) as usize != body.value().len()
        {
            return Err("Fixture mapping mismatch".into());
        }
        let mut bytes = vec![0; body.value().len()];
        let mut packed = [0; SIZE];
        source.read_exact(&mut bytes)?;
        source.read_exact(&mut packed)?;
        if bytes != body.value().as_bytes()
            || packed != row.value()
            || !texts.insert(Sha256::digest(&bytes))
            || !directions.insert(Sha256::digest(&packed[4..]))
        {
            return Err(format!("Mismatch or duplicate at row {}", index + 1).into());
        }
    }
    if source.read(&mut [0])? != 0 {
        return Err("Unexpected trailing bytes".into());
    }
    println!(
        "{}",
        json!({"texts":texts.len(),"directions":directions.len()})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn directory(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "native-{}-{}-{}",
            label,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }
    #[test]
    fn native_revisions_recover_after_reopen_and_never_resurrect_archives() {
        let path = directory("history");
        create(&path, None, 0).unwrap();
        assert!(create(&path, None, 0).is_err());
        let mut store = Store::open(&path).unwrap();
        let vector = encode("Violet ferry.");
        store
            .write(None, Some(("Violet ferry.", &vector)), false)
            .unwrap();
        let other = encode("Orange train.");
        assert!(store
            .write(Some((1, 2)), Some(("Wrong version", &other)), false)
            .is_err());
        assert_eq!(store.get(1, None).unwrap()["content"], "Violet ferry.");
        store
            .write(Some((1, 1)), Some(("Orange train.", &other)), false)
            .unwrap();
        assert_eq!(store.get(1, Some(1)).unwrap()["content"], "Violet ferry.");
        assert_eq!(store.get(1, None).unwrap()["revision"], 2);
        store.write(Some((1, 2)), None, true).unwrap();
        assert!(store
            .engine
            .search("Orange train", &other, None, false)
            .unwrap()
            .top
            .is_empty());
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.get(1, None).unwrap()["archived"], true);
        assert!(store
            .engine
            .search("Orange train", &other, None, false)
            .unwrap()
            .top
            .is_empty());
        assert!(store
            .write(Some((1, 3)), Some(("Changed", &other)), false)
            .is_err());
        store.write(Some((1, 3)), None, false).unwrap();
        assert_eq!(
            store
                .engine
                .search("Orange train", &other, None, false)
                .unwrap()
                .top,
            vec![1]
        );
        assert_eq!(store.get(1, Some(3)).unwrap()["archived"], true);
        assert_eq!(store.get(1, None).unwrap()["revision"], 4);
        drop(store);
        std::fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn failed_index_refresh_reports_the_committed_id_and_recovers_once() {
        let path = directory("refresh");
        create(&path, None, 0).unwrap();
        let mut store = Store::open(&path).unwrap();
        // Force the derived file write to fail after the redb commit.
        store.scratch = File::open(path.join("ready")).unwrap();
        let vector = encode("Violet ferry.");
        let message = store
            .write(None, Some(("Violet ferry.", &vector)), false)
            .unwrap_err()
            .to_string();
        assert!(message.contains("Committed memory 1 revision 1"));
        assert!(!store.valid);
        assert!(store
            .write(None, Some(("Violet ferry.", &vector)), false)
            .is_err());
        drop(store);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.count, 1);
        assert_eq!(reopened.get(1, None).unwrap()["content"], "Violet ferry.");
        assert_eq!(
            reopened
                .engine
                .search("Violet ferry", &vector, None, false)
                .unwrap()
                .top,
            vec![1]
        );
        drop(reopened);
        fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn truncated_import_cannot_be_served_or_overwritten() {
        let path = directory("incomplete");
        assert!(create(&path, Some(&mut &b"bad"[..]), 1).is_err());
        assert!(Store::open(&path).is_err());
        assert!(create(&path, None, 0).is_err());
        std::fs::remove_dir_all(path).unwrap();
    }
}

#[cfg(all(unix, test))]
#[test]
fn rejects_aliases_and_exposed_directories() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let root = std::env::temp_dir().join(format!("mp-native-paths-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let path = root.join("vault");
    create(&path, None, 0).unwrap();
    symlink(&path, root.join("alias")).unwrap();
    assert!(Store::open(&root.join("alias")).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(Store::open(&path).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    fs::rename(path.join("ready"), root.join("marker")).unwrap();
    symlink(root.join("marker"), path.join("ready")).unwrap();
    assert!(Store::open(&path).is_err());
    fs::remove_dir_all(root).unwrap();
}
