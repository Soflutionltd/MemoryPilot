//! A recovery image is a standalone redb file containing only sealed values.
//! Supply a newly created, private file; publish it only after verification.
use super::*;

pub(super) struct Snapshot {
    base: Transfer,
    read: redb::ReadTransaction,
    binding: [u8; 32],
    head: (u64, [u8; 32]),
    pub(super) owner: String,
}
impl Vault {
    pub(super) fn snapshot(&self) -> Result<Snapshot> {
        if self.checkpoint_failed {
            return Err("Checkpoint unavailable".into());
        }
        Ok(Snapshot {
            base: Transfer {
                db: self.base.db.clone(),
                key: self.base.key.clone(),
            },
            read: self.base.db.begin_read()?,
            binding: self.binding,
            head: self.head,
            owner: self.state.owner.clone(),
        })
    }
    pub fn export_version(&self, destination: &File, key: &[u8; 32]) -> Result<[u8; 32]> {
        self.snapshot()?.export_version(destination, key)
    }
    pub fn rekey_into(&self, image: Transfer, destination: &File) -> Result<[u8; 32]> {
        self.snapshot()?.rekey_into(image, destination)
    }
}
impl Snapshot {
    /// Re-encrypt a consistent snapshot with an independent destination key.
    /// The new ciphertext chain has its own checkpoint. No active key is exported.
    pub fn export_version(&self, destination: &File, key: &[u8; 32]) -> Result<[u8; 32]> {
        if !destination.metadata()?.is_file() || destination.metadata()?.len() != 0 {
            return Err("New recovery file required".into());
        }
        let image = Transfer::from_file(destination.try_clone()?, key)?;
        self.rekey_into(image, destination)
    }
    pub fn rekey_into(&self, image: Transfer, destination: &File) -> Result<[u8; 32]> {
        if image.db.begin_read()?.list_tables()?.next().is_some() {
            return Err("Expected empty image".into());
        }
        let source = &self.read;
        let journal = source.open_table(LOG)?;
        let encrypted = journal.get(HEAD)?.ok_or("Missing source head")?;
        let head: (u64, [u8; 32]) = self
            .base
            .decrypt(&context(&self.binding, HEAD), encrypted.value())?;
        if head != self.head || journal.len()? != head.0 + 1 {
            return Err("Source changed during backup".into());
        }
        let manifest = self.base.manifest()?;
        let blocks = source.open_table(BLOCKS)?;
        let write = image.db.begin_write()?;
        {
            let mut table = write.open_table(BLOCKS)?;
            for id in 0..blocks.len()? {
                let tag = aad(id);
                let from = blocks.get(id)?.ok_or("Missing source block")?;
                let raw = from.value();
                if raw.len() < 40 {
                    return Err("Truncated source".into());
                }
                let clear = Zeroizing::new(
                    self.base
                        .key
                        .decrypt(
                            XNonce::from_slice(&raw[..24]),
                            Payload {
                                msg: &raw[24..],
                                aad: &tag,
                            },
                        )
                        .map_err(|_| "Invalid source")?,
                );
                let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
                let sealed = image
                    .key
                    .encrypt(
                        &nonce,
                        Payload {
                            msg: &clear,
                            aad: &tag,
                        },
                    )
                    .map_err(|_| "Encryption failed")?;
                table.insert(
                    id,
                    [nonce.as_slice(), sealed.as_slice()].concat().as_slice(),
                )?;
            }
        }
        let mut previous = [0; 32];
        let mut chain = [0; 32];
        {
            let mut table = write.open_table(LOG)?;
            for seq in 0..head.0 {
                let raw = journal.get(seq)?.ok_or("Missing source event")?;
                let aad = context(&self.binding, seq);
                let mut event: Entry = self.base.decrypt(&aad, raw.value())?;
                if event.previous != previous {
                    return Err("Broken source chain".into());
                }
                previous = Sha256::digest(raw.value()).into();
                event.previous = chain;
                let rewrapped = image.encrypt(&aad, &event)?;
                chain = Sha256::digest(&rewrapped).into();
                table.insert(seq, rewrapped.as_slice())?;
            }
            if previous != head.1 {
                return Err("Stale source chain".into());
            }
            let sealed = image.encrypt(&context(&self.binding, HEAD), &(head.0, chain))?;
            table.insert(HEAD, sealed.as_slice())?;
        }
        write.commit()?;
        destination.sync_all()?;
        let checked = Vault::restore(image, &self.owner, chain)?;
        if checked.base.manifest()? != manifest || checked.head.0 != head.0 {
            return Err("Recovery mismatch".into());
        }
        Ok(chain)
    }
}
impl Vault {
    pub fn checkpoint(&self) -> [u8; 32] {
        self.head.1
    }

    /// Hold a consistent read transaction while copying both tables. The
    /// caller retains the key in its separate credential store.
    pub fn backup(&self, destination: &File) -> Result<[u8; 32]> {
        if !destination.metadata()?.is_file() || destination.metadata()?.len() != 0 {
            return Err("Expected an empty backup file".into());
        }
        let source = self.base.db.begin_read()?;
        let target = Database::builder()
            .set_cache_size(8 * 1024 * 1024)
            .create_file(destination.try_clone()?)?;
        let write = target.begin_write()?;
        for definition in [BLOCKS, LOG] {
            let original = source.open_table(definition)?;
            let mut table = write.open_table(definition)?;
            for item in original.iter()? {
                let (index, bytes) = item?;
                if table.insert(index.value(), bytes.value())?.is_some() {
                    return Err("Backup collision".into());
                }
            }
        }
        write.commit()?;
        drop(target);
        destination.sync_all()?;
        let restored = self.recover_copy(destination)?;
        if self.head != restored.head || self.binding != restored.binding {
            return Err("Recovery state mismatch".into());
        }
        Ok(self.head.1)
    }
    fn recover_copy(&self, file: &File) -> Result<Self> {
        let db = Database::builder()
            .set_cache_size(8 * 1024 * 1024)
            .create_file(file.try_clone()?)?;
        let copy = Transfer {
            db: std::sync::Arc::new(db),
            key: self.base.key.clone(),
        };
        Self::restore(copy, &self.state.owner, self.head.1)
    }
    /// Require the saved checkpoint to distinguish a valid older backup.
    pub fn restore(copy: Transfer, owner: &str, checkpoint: [u8; 32]) -> Result<Self> {
        let restored = Self::open(copy, owner)?;
        if restored.head.1 != checkpoint {
            return Err("Unexpected recovery checkpoint".into());
        }
        for relation in restored.base.manifest()? {
            restored.base.visit(&relation, |_| Ok(()))?;
        }
        Ok(restored)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn private_file(name: &str) -> Result<File> {
        let path = std::env::temp_dir().join(format!("mp-recovery-{name}-{}", std::process::id()));
        let f = File::create_new(&path)?;
        std::fs::remove_file(path)?;
        Ok(f)
    }
    #[test]
    fn version_is_recoverable_without_active_key() -> Result<()> {
        let source = private_file("rotate-source")?;
        let target = private_file("rotated")?;
        let store = Transfer::from_file(source, &[1; 32])?;
        store.seal(&[])?;
        let mut vault = Vault::provision(store, "owner")?;
        vault.set_full_default(true)?;
        let permit = vault.connect("local")?;
        let id = vault
            .session("owner", "local", &permit)?
            .add(Scope::Global, "fact", "test")?;
        let frozen = vault.snapshot()?;
        vault
            .session("owner", "local", &permit)?
            .change(&id, 1, Change::Replace("newer"))?;
        let head = frozen.export_version(&target, &[2; 32])?;
        assert_ne!(head, vault.checkpoint());
        assert!(vault.export_version(&target, &[2; 32]).is_err());
        assert!(Vault::restore(
            Transfer::from_file(target.try_clone()?, &[1; 32])?,
            "owner",
            head
        )
        .is_err());
        assert!(Vault::restore(
            Transfer::from_file(target.try_clone()?, &[2; 32])?,
            "owner",
            vault.checkpoint()
        )
        .is_err());
        let mut restored = Vault::restore(Transfer::from_file(target, &[2; 32])?, "owner", head)?;
        assert_eq!(
            restored
                .session("owner", "local", &permit)?
                .get(&id)
                .unwrap()
                .content,
            "test"
        );
        Ok(())
    }
    #[test]
    fn backup_is_independent_and_rejects_wrong_checkpoints() -> Result<()> {
        let file = private_file("source")?;
        let target = private_file("image")?;
        let base = Transfer::from_file(file, &[8; 32])?;
        base.seal(&[])?;
        let mut vault = Vault::provision(base, "owner")?;
        let key = vault.connect("first")?;
        vault.set_full_default(true)?;
        let id = vault
            .session("owner", "first", &key)?
            .add(Scope::Global, "fact", "sample")?;
        let checkpoint = vault.backup(&target)?;
        assert!(vault.backup(&target).is_err());
        vault
            .session("owner", "first", &key)?
            .change(&id, 1, Change::Archive)?;
        let current = vault.head.1;
        drop(vault);
        let source = || Transfer::from_file(target.try_clone()?, &[8; 32]);
        assert!(Vault::restore(source()?, "owner", current).is_err());
        assert!(Vault::restore(source()?, "other", checkpoint).is_err());
        assert!(Vault::restore(
            Transfer::from_file(target.try_clone()?, &[1; 32])?,
            "owner",
            checkpoint
        )
        .is_err());
        let mut restored = Vault::restore(source()?, "owner", checkpoint)?;
        assert_eq!(
            restored
                .session("owner", "first", &key)?
                .list(false)
                .count(),
            1
        );
        Ok(())
    }
}
