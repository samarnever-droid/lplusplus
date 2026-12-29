//! A bounded snapshot of Cranelift stencils. Only machine compilation is
//! cached. Validation, lowering (including ABI and ownership decisions),
//! declaration of symbols, relocation and object assembly run every time.
//! Cranelift keys the full function stencil, signatures, ISA and flags and
//! reapplies the current function's symbol bindings and source locations.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cranelift_codegen::incremental_cache::CacheKvStore;
use cranelift_codegen::isa::TargetIsa;
use sha2::{Digest, Sha256};

type Key = [u8; 32];
type Entries = BTreeMap<Key, Vec<u8>>;
const MAX_BYTES: usize = 64 << 20;

pub(super) struct Cache {
    path: PathBuf,
    previous: Entries,
    current: Entries,
    bytes: usize,
    hits: usize,
    requests: usize,
}

// Each worker borrows the previous snapshot and returns a single update.
// This keeps the parallel part lock-free and writes in MIR order.
#[derive(Default)]
pub(super) struct Update {
    hit: bool,
    entry: Option<(Key, Vec<u8>)>,
}

struct Lookup<'a> {
    entries: &'a Entries,
    update: &'a mut Update,
    key: std::cell::Cell<Option<Key>>,
}

impl CacheKvStore for Lookup<'_> {
    fn get(&self, key: &[u8]) -> Option<Cow<'_, [u8]>> {
        self.key.set(key.try_into().ok());
        self.entries
            .get(key)
            .map(|bytes| Cow::Borrowed(bytes.as_slice()))
    }

    fn insert(&mut self, key: &[u8], bytes: Vec<u8>) {
        if let Ok(key) = key.try_into() {
            self.update.entry = Some((key, bytes));
        }
    }
}

impl Cache {
    pub(super) fn open(isa: &dyn TargetIsa) -> Option<Self> {
        if std::env::var_os("LPP_NO_CACHE").is_some() {
            return None;
        }
        let root = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
        // A compiler rebuild also invalidates snapshots of the same version.
        let mut hash = Sha256::new();
        let mut exe = File::open(std::env::current_exe().ok()?).ok()?;
        io::copy(&mut exe, &mut hash).ok()?;
        hash.update(env!("CARGO_PKG_VERSION"));
        hash.update(std::env::current_dir().ok()?.as_os_str().as_encoded_bytes());
        hash.update(isa.triple().to_string());
        hash.update(isa.flags().to_string());
        let path = root
            .join("lpp/clif-v1")
            .join(format!("{:x}", hash.finalize()));
        let previous = read_snapshot(&path).unwrap_or_default();
        Some(Self {
            path,
            previous,
            current: Entries::new(),
            bytes: 32,
            hits: 0,
            requests: 0,
        })
    }

    pub(super) fn compile(
        &self,
        ctx: &mut cranelift_codegen::Context,
        isa: &dyn TargetIsa,
    ) -> Result<Update, String> {
        let mut update = Update::default();
        let mut lookup = Lookup {
            entries: &self.previous,
            update: &mut update,
            key: Default::default(),
        };
        let (_, hit) = ctx
            .compile_with_cache(isa, &mut lookup, &mut Default::default())
            .map_err(|error| format!("{error:?}"))?;
        if hit && let Some(key) = lookup.key.get() {
            update.hit = true;
            update.entry = Some((key, self.previous[&key].clone()));
        }
        Ok(update)
    }

    pub(super) fn record(&mut self, update: Update) {
        self.requests += 1;
        self.hits += usize::from(update.hit);
        if let Some((key, bytes)) = update.entry
            && self.bytes + 36 + bytes.len() <= MAX_BYTES
            && let std::collections::btree_map::Entry::Vacant(slot) = self.current.entry(key)
        {
            self.bytes += 36 + bytes.len();
            slot.insert(bytes);
        }
    }

    pub(super) fn finish(self) {
        if std::env::var_os("LPP_PROFILE").is_some() {
            eprintln!(
                "[profile] Cranelift cache hits: {}/{}",
                self.hits, self.requests
            );
        }
        if self.hits != self.requests {
            let _ = write_snapshot(&self.path, &self.current);
        }
    }
}

fn read_snapshot(path: &Path) -> Option<Entries> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_BYTES {
        return None;
    }
    let (checksum, mut data) = bytes.split_at_checked(32)?;
    if Sha256::digest(data)[..] != *checksum {
        return None;
    }
    let mut entries = Entries::new();
    while !data.is_empty() {
        let (key, rest) = data.split_at_checked(32)?;
        let (size, rest) = rest.split_at_checked(4)?;
        let size = u32::from_le_bytes(size.try_into().ok()?) as usize;
        let (blob, rest) = rest.split_at_checked(size)?;
        entries.insert(key.try_into().ok()?, blob.to_vec());
        data = rest;
    }
    Some(entries)
}

fn write_snapshot(path: &Path, entries: &Entries) -> io::Result<()> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    fs::create_dir_all(path.parent().unwrap())?;
    let mut data = Vec::new();
    for (key, bytes) in entries {
        data.extend_from_slice(key);
        data.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        data.extend_from_slice(bytes);
    }
    let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("{}-{seq}.tmp", std::process::id()));
    let mut file = File::create_new(&tmp)?;
    let result = (|| {
        file.write_all(&Sha256::digest(&data))?;
        file.write_all(&data)?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
