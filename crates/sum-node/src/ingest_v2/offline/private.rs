//! Private files prepared offline (SNIP #57, item 2): encrypted at
//! preparation, published later by their owner.
//!
//! A Private file's merkle root is the root of its ciphertext under a fresh
//! file key (`K_file`), so it exists only once the file is encrypted.
//! Preparation therefore encrypts, and keeps what publication needs:
//!
//! | File | Contents |
//! |---|---|
//! | `prepared.json` | Format, version, root, sizes, chunk count, the BLAKE3 of `manifest.enc`, the owner, the access list (each address with its X25519 public key, its expiry and `K_file` wrapped to it), and a seal. |
//! | `ciphertext.bin` | The ciphertext chunks, contiguous, exactly as they are pushed. |
//! | `manifest.enc` | The manifest, encrypted under `K_file`, exactly as it is pushed. |
//!
//! `K_file` is generated, used and zeroized inside [`PreparedPrivate::create`]
//! and is never written; only the wrapped bundles (the same 80-byte values
//! the registration carries on chain) are kept. No plaintext is written,
//! and the plaintext file name is only inside `manifest.enc`. Every file is
//! created mode 0600 in a mode-0700 directory.
//!
//! The seal is a keyed BLAKE3 of `prepared.json` (without the seal), under
//! a key derived from `K_file`. [`PreparedPrivate::open`] needs no key and
//! checks everything the ciphertext and `manifest.enc` determine;
//! [`PreparedPrivate::unseal`], at publication, opens the owner's bundle
//! with the owner's key, checks the seal (so a changed access list, size or
//! expiry is refused), decrypts the manifest and checks it against the
//! ciphertext, then zeroizes `K_file` again.

use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sum_crypto::{decrypt_manifest, unwrap_for_self, x25519_keypair_from_ed25519_seed};
use sum_store::chunker::BinaryChunker;
use sum_types::storage::{CHUNK_SIZE, DataManifest};
use zeroize::Zeroizing;

use super::{
    DESCRIPTOR_FILE, PREPARED_VERSION, create_new_private_file, hex0x, is_empty_dir,
    move_into_place, parent_of, parse_hex0x, private_tempdir_in, sync_dir, utf8_file_name,
    write_new_file,
};
use crate::client::check_file_name;
use crate::ingest_v2::{
    PRIVATE_PLAINTEXT_CHUNK_SIZE, PrivateIngestSpec, encrypt_private_into, wrap_initial_access,
};
use crate::tx_builder::{AccessEntryV2Mirror, Bundle80};

/// The `format` field of a prepared Private directory's `prepared.json`.
pub const PREPARED_PRIVATE_FORMAT: &str = "sum-node/prepared-private";

const CIPHERTEXT_FILE: &str = "ciphertext.bin";
const ENCRYPTED_MANIFEST_FILE: &str = "manifest.enc";
/// BLAKE3 `derive_key` context of the descriptor seal key.
const SEAL_CONTEXT: &str = "sum-node 2026-12 prepared-private descriptor seal v1";

/// One entry of the access list, as `prepared.json` holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AccessRecord {
    /// L1 address, `0x` + 40 hex digits.
    address: String,
    /// The X25519 public key `K_file` was wrapped to.
    x25519_public_key: String,
    /// Access expiry height; always `None` for the owner.
    expires_at: Option<u64>,
    /// `K_file` wrapped to `x25519_public_key` with `address` as AAD: the
    /// 80-byte bundle the registration carries.
    key_bundle: String,
}

/// `prepared.json` of a Private preparation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateDescriptor {
    format: String,
    version: u32,
    visibility: String,
    /// Root of the ciphertext.
    merkle_root: String,
    plaintext_size_bytes: u64,
    stored_size_bytes: u64,
    chunk_count: u32,
    /// BLAKE3 of `manifest.enc`.
    encrypted_manifest_blake3: String,
    /// The owner's L1 address; also the first access entry.
    owner: String,
    /// Owner first, then each recipient.
    access: Vec<AccessRecord>,
    /// Keyed BLAKE3 of this descriptor with `seal` empty, under a key
    /// derived from `K_file`.
    seal: String,
}

impl PrivateDescriptor {
    fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    fn seal_under(&self, k_file: &[u8; 32]) -> Result<String> {
        let unsealed = Self {
            seal: String::new(),
            ..self.clone()
        };
        let key = Zeroizing::new(blake3::derive_key(SEAL_CONTEXT, k_file));
        Ok(hex0x(
            blake3::keyed_hash(&key, &unsealed.to_bytes()?).as_bytes(),
        ))
    }
}

/// A Private file prepared for publishing later: a directory written by
/// [`Self::create_from_file`] or [`Self::create_from_bytes`] and checked by
/// [`Self::open`]. See the [module docs](self) for its files. Publishing
/// ([`crate::ingest_v2::IngestPipeline::publish_prepared`]) adds
/// `journal/` and needs the owner's key.
#[derive(Debug, Clone)]
pub struct PreparedPrivate {
    dir: PathBuf,
    descriptor: PrivateDescriptor,
    merkle_root: [u8; 32],
    owner: [u8; 20],
    initial_access: Vec<AccessEntryV2Mirror>,
    /// The ciphertext, chunked as an archive sees it (no plaintext hashes).
    ciphertext_manifest: DataManifest,
}

/// What [`PreparedPrivate::unseal`] gives publication. No `K_file`.
pub(crate) struct UnsealedPrivate {
    /// The plaintext-side manifest, decrypted from `manifest.enc`.
    pub manifest: DataManifest,
    /// `ciphertext.bin`, mapped.
    pub ciphertext: memmap2::Mmap,
    pub encrypted_manifest_bytes: Vec<u8>,
    pub initial_access: Vec<AccessEntryV2Mirror>,
    pub stored_size_bytes: u64,
}

/// Prints the manifest's root and the sizes, never the bytes.
impl std::fmt::Debug for UnsealedPrivate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnsealedPrivate")
            .field("merkle_root", &hex0x(&self.manifest.merkle_root))
            .field("ciphertext_len", &self.ciphertext.len())
            .field(
                "encrypted_manifest_len",
                &self.encrypted_manifest_bytes.len(),
            )
            .field("access_entries", &self.initial_access.len())
            .finish()
    }
}

impl PreparedPrivate {
    /// Encrypt `data`, under the name `file_name`, for `spec`'s owner and
    /// recipients, into `dir`. No network, no secret key: only the
    /// owner's and the recipients' addresses and X25519 public keys.
    ///
    /// `file_name` must be one path component (not empty, no `/`, not `.`
    /// or `..`). The owner may not also be a recipient, and no recipient
    /// may appear twice. `dir` must not exist or be an empty directory: a
    /// Private preparation uses a fresh file key every time, so an existing
    /// one is never taken for the same input. The directory is written
    /// under a temporary name next to `dir` and renamed into place once
    /// every file is synced, so an interrupted preparation never leaves a
    /// partial `dir`.
    pub fn create_from_bytes(
        file_name: &str,
        data: &[u8],
        spec: &PrivateIngestSpec,
        dir: &Path,
    ) -> Result<Self> {
        check_file_name(file_name).context("prepare")?;
        Self::create(dir, file_name, data, spec, fresh_k_file())
    }

    /// Encrypt the file at `src`, under its own file name (valid UTF-8),
    /// into `dir`. `src` is read in place and is not copied. See
    /// [`Self::create_from_bytes`].
    pub fn create_from_file(src: &Path, spec: &PrivateIngestSpec, dir: &Path) -> Result<Self> {
        let file_name = utf8_file_name(src)?;
        let input =
            fs::File::open(src).with_context(|| format!("prepare: open {}", src.display()))?;
        let len = input
            .metadata()
            .with_context(|| format!("prepare: stat {}", src.display()))?
            .len();
        if len == 0 {
            bail!("prepare: {file_name} is empty; there is nothing to publish");
        }
        // SAFETY: a read-only private mapping of a file this call opened;
        // it is dropped before this returns.
        let plaintext = unsafe { memmap2::Mmap::map(&input) }
            .with_context(|| format!("prepare: map {}", src.display()))?;
        Self::create(dir, file_name, &plaintext, spec, fresh_k_file())
    }

    pub(super) fn create(
        dir: &Path,
        file_name: &str,
        plaintext: &[u8],
        spec: &PrivateIngestSpec,
        k_file: Zeroizing<[u8; 32]>,
    ) -> Result<Self> {
        if plaintext.is_empty() {
            bail!("prepare: {file_name} is empty; there is nothing to publish");
        }
        check_spec(spec)?;
        refuse_existing(dir)?;
        let parent = parent_of(dir);
        let staging = private_tempdir_in(parent, ".sum-prepare-").with_context(|| {
            format!(
                "prepare: create a staging directory in {}",
                parent.display()
            )
        })?;

        let ciphertext_path = staging.path().join(CIPHERTEXT_FILE);
        let encrypted = {
            let file = create_new_private_file(&ciphertext_path)
                .with_context(|| format!("prepare: create {}", ciphertext_path.display()))?;
            let mut out = BufWriter::new(file);
            let encrypted =
                encrypt_private_into(plaintext, file_name.to_string(), &k_file, &mut out)
                    .context("prepare: encrypt")?;
            out.into_inner()
                .map_err(|e| anyhow!("prepare: write the ciphertext: {}", e.error()))?
                .sync_all()
                .context("prepare: sync the ciphertext")?;
            encrypted
        };
        let initial_access = wrap_initial_access(&k_file, spec).context("prepare")?;
        let mut descriptor = PrivateDescriptor {
            format: PREPARED_PRIVATE_FORMAT.to_string(),
            version: PREPARED_VERSION,
            visibility: "private".to_string(),
            merkle_root: hex0x(&encrypted.manifest.merkle_root),
            plaintext_size_bytes: encrypted.manifest.total_size_bytes,
            stored_size_bytes: encrypted.stored_size_bytes,
            chunk_count: encrypted.manifest.chunk_count,
            encrypted_manifest_blake3: hex0x(
                blake3::hash(&encrypted.encrypted_manifest_bytes).as_bytes(),
            ),
            owner: hex0x(&spec.owner_l1_address),
            access: access_records(spec, &initial_access),
            seal: String::new(),
        };
        descriptor.seal = descriptor.seal_under(&k_file)?;
        // The file key is not needed again: zeroized here, never written.
        drop(k_file);

        write_new_file(&staging.path().join(ENCRYPTED_MANIFEST_FILE), |f| {
            f.write_all(&encrypted.encrypted_manifest_bytes)
        })
        .context("prepare: write the encrypted manifest")?;
        let descriptor_bytes = descriptor.to_bytes()?;
        write_new_file(&staging.path().join(DESCRIPTOR_FILE), |f| {
            f.write_all(&descriptor_bytes)
        })
        .context("prepare: write the descriptor")?;
        sync_dir(staging.path())?;

        // Checked again: something may have appeared at `dir` meanwhile.
        refuse_existing(dir)?;
        move_into_place(staging, dir)?;
        Self::open(dir)
    }

    /// Open the prepared directory `dir` and check, without any key,
    /// everything the files determine: the descriptor's form, its access
    /// list (owner first, no repeated address, 80-byte bundles), its sizes,
    /// the BLAKE3 of `manifest.enc`, and the ciphertext, which is chunked
    /// again and must give the recorded root, chunk count and size. The
    /// seal and the manifest's contents are checked by [`Self::unseal`].
    pub fn open(dir: &Path) -> Result<Self> {
        let fail = |what: String| anyhow!("prepared directory {}: {what}", dir.display());
        let path = dir.join(DESCRIPTOR_FILE);
        let bytes = fs::read(&path)
            .with_context(|| format!("prepared directory: read {}", path.display()))?;
        let descriptor: PrivateDescriptor = serde_json::from_slice(&bytes)
            .with_context(|| format!("prepared directory: parse {}", path.display()))?;
        if descriptor.format != PREPARED_PRIVATE_FORMAT {
            return Err(fail(format!(
                "format {:?}, expected {PREPARED_PRIVATE_FORMAT:?}",
                descriptor.format
            )));
        }
        if descriptor.version != PREPARED_VERSION {
            return Err(fail(format!(
                "version {}; this build reads version {PREPARED_VERSION}",
                descriptor.version
            )));
        }
        if descriptor.visibility != "private" {
            return Err(fail(format!(
                "visibility {:?}; a {PREPARED_PRIVATE_FORMAT:?} directory is \"private\"",
                descriptor.visibility
            )));
        }
        if descriptor.to_bytes()? != bytes {
            return Err(fail(format!(
                "{DESCRIPTOR_FILE} is not in the form this build writes"
            )));
        }
        let merkle_root: [u8; 32] = parse_hex0x(&descriptor.merkle_root, "merkle_root")?;
        let owner: [u8; 20] = parse_hex0x(&descriptor.owner, "owner")?;
        let initial_access =
            parse_access(&descriptor, owner).map_err(|e| fail(format!("{e:#}")))?;

        let chunk_count = u64::from(descriptor.chunk_count);
        let plaintext_chunks = descriptor
            .plaintext_size_bytes
            .div_ceil(PRIVATE_PLAINTEXT_CHUNK_SIZE as u64);
        // Checked: the descriptor is input, and may be anything.
        let expected_stored = chunk_count
            .checked_mul(sum_crypto::TAG_SIZE as u64)
            .and_then(|tags| descriptor.plaintext_size_bytes.checked_add(tags));
        if chunk_count == 0
            || plaintext_chunks != chunk_count
            || expected_stored != Some(descriptor.stored_size_bytes)
            || descriptor.stored_size_bytes.div_ceil(CHUNK_SIZE) != chunk_count
        {
            return Err(fail(format!(
                "the sizes in {DESCRIPTOR_FILE} are inconsistent (plaintext {}, stored {}, \
                 {} chunks)",
                descriptor.plaintext_size_bytes,
                descriptor.stored_size_bytes,
                descriptor.chunk_count
            )));
        }

        let encrypted_manifest =
            fs::read(dir.join(ENCRYPTED_MANIFEST_FILE)).with_context(|| {
                format!(
                    "prepared directory {}: read {ENCRYPTED_MANIFEST_FILE}",
                    dir.display()
                )
            })?;
        if hex0x(blake3::hash(&encrypted_manifest).as_bytes())
            != descriptor.encrypted_manifest_blake3
        {
            return Err(fail(format!(
                "{ENCRYPTED_MANIFEST_FILE} does not match {DESCRIPTOR_FILE}"
            )));
        }
        let ciphertext_path = dir.join(CIPHERTEXT_FILE);
        let (mmap, ciphertext_manifest) = BinaryChunker::chunk_file(&ciphertext_path)
            .with_context(|| format!("prepared directory: chunk {}", ciphertext_path.display()))?;
        drop(mmap);
        if ciphertext_manifest.merkle_root != merkle_root
            || ciphertext_manifest.chunk_count != descriptor.chunk_count
            || ciphertext_manifest.total_size_bytes != descriptor.stored_size_bytes
        {
            return Err(fail(format!(
                "the ciphertext does not match {DESCRIPTOR_FILE} (root {}, {} chunks, {} bytes); \
                 it changed after preparation",
                hex0x(&ciphertext_manifest.merkle_root),
                ciphertext_manifest.chunk_count,
                ciphertext_manifest.total_size_bytes
            )));
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            descriptor,
            merkle_root,
            owner,
            initial_access,
            ciphertext_manifest,
        })
    }

    /// The directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The file's merkle root: the root of its ciphertext, its identity on
    /// chain.
    pub fn merkle_root(&self) -> [u8; 32] {
        self.merkle_root
    }

    /// The owner's L1 address: the only account that can publish it.
    pub fn owner(&self) -> [u8; 20] {
        self.owner
    }

    /// The addresses with access, owner first.
    pub fn access_addresses(&self) -> Vec<[u8; 20]> {
        self.initial_access.iter().map(|e| e.address).collect()
    }

    /// The plaintext size in bytes.
    pub fn plaintext_size_bytes(&self) -> u64 {
        self.descriptor.plaintext_size_bytes
    }

    /// The ciphertext size in bytes: the registration's `stored_size_bytes`.
    pub fn stored_size_bytes(&self) -> u64 {
        self.descriptor.stored_size_bytes
    }

    /// The number of chunks.
    pub fn chunk_count(&self) -> u32 {
        self.descriptor.chunk_count
    }

    /// Open the preparation for publication by the account `my_addr`, whose
    /// Ed25519 seed is `seed`: unwrap `K_file` from the owner's bundle,
    /// check the seal, decrypt `manifest.enc` and check it against the
    /// ciphertext. `K_file` is zeroized before this returns.
    pub(crate) fn unseal(&self, seed: &[u8; 32], my_addr: [u8; 20]) -> Result<UnsealedPrivate> {
        let fail = |what: String| anyhow!("prepared directory {}: {what}", self.dir.display());
        if my_addr != self.owner {
            return Err(fail(format!(
                "it was prepared for the owner {}, not for this account ({})",
                sum_net::l1_address_base58(&self.owner),
                sum_net::l1_address_base58(&my_addr)
            )));
        }
        let owner_entry = &self.descriptor.access[0];
        let (secret, public) = x25519_keypair_from_ed25519_seed(seed);
        let secret = Zeroizing::new(secret);
        if owner_entry.x25519_public_key != hex0x(&public) {
            return Err(fail(format!(
                "the owner's key bundle was made for X25519 key {}, not for this account's \
                 encryption key {}",
                owner_entry.x25519_public_key,
                hex0x(&public)
            )));
        }
        let bundle: [u8; 80] = parse_hex0x(&owner_entry.key_bundle, "owner key bundle")?;
        let k_file =
            Zeroizing::new(unwrap_for_self(&bundle, &secret, &self.owner).map_err(|e| {
                fail(format!(
                    "the owner's key bundle does not open with this account's key ({e:?})"
                ))
            })?);
        drop(secret);
        let seal = self.descriptor.seal_under(&k_file)?;
        if !constant_time_eq(seal.as_bytes(), self.descriptor.seal.as_bytes()) {
            return Err(fail(format!(
                "{DESCRIPTOR_FILE} was changed after preparation (its seal does not match)"
            )));
        }
        let encrypted_manifest_bytes = fs::read(self.dir.join(ENCRYPTED_MANIFEST_FILE))
            .with_context(|| format!("read {ENCRYPTED_MANIFEST_FILE}"))?;
        if hex0x(blake3::hash(&encrypted_manifest_bytes).as_bytes())
            != self.descriptor.encrypted_manifest_blake3
        {
            return Err(fail(format!(
                "{ENCRYPTED_MANIFEST_FILE} changed after it was checked"
            )));
        }
        let cbor = Zeroizing::new(
            decrypt_manifest(&k_file, &encrypted_manifest_bytes).map_err(|e| {
                fail(format!(
                    "{ENCRYPTED_MANIFEST_FILE} does not decrypt ({e:?})"
                ))
            })?,
        );
        drop(k_file);
        let manifest: DataManifest = ciborium::de::from_reader(cbor.as_slice())
            .map_err(|e| fail(format!("{ENCRYPTED_MANIFEST_FILE} is not a manifest: {e}")))?;
        self.check_manifest(&manifest)
            .map_err(|e| fail(format!("{e:#}")))?;

        let ciphertext_path = self.dir.join(CIPHERTEXT_FILE);
        let file = fs::File::open(&ciphertext_path)
            .with_context(|| format!("open {}", ciphertext_path.display()))?;
        // SAFETY: a read-only mapping of the prepared ciphertext, which
        // `open` checked; publication reads chunks from it.
        let ciphertext = unsafe { memmap2::Mmap::map(&file) }
            .with_context(|| format!("map {}", ciphertext_path.display()))?;
        if ciphertext.len() as u64 != self.descriptor.stored_size_bytes {
            return Err(fail(format!(
                "{CIPHERTEXT_FILE} changed after it was checked"
            )));
        }
        Ok(UnsealedPrivate {
            manifest,
            ciphertext,
            encrypted_manifest_bytes,
            initial_access: self.initial_access.clone(),
            stored_size_bytes: self.descriptor.stored_size_bytes,
        })
    }

    /// The decrypted manifest must describe this ciphertext: the same
    /// root, sizes and chunk count, and per chunk the same offset, size,
    /// hash and CID, with a plaintext hash.
    fn check_manifest(&self, manifest: &DataManifest) -> Result<()> {
        let expected = &self.ciphertext_manifest;
        if manifest.merkle_root != self.merkle_root
            || manifest.chunk_count != self.descriptor.chunk_count
            || manifest.total_size_bytes != self.descriptor.plaintext_size_bytes
            || manifest.chunks.len() != expected.chunks.len()
        {
            bail!(
                "the decrypted manifest does not describe this file (root {}, {} chunks, {} \
                 bytes)",
                hex0x(&manifest.merkle_root),
                manifest.chunk_count,
                manifest.total_size_bytes
            );
        }
        check_file_name(&manifest.file_name).context("the decrypted manifest")?;
        for (got, want) in manifest.chunks.iter().zip(&expected.chunks) {
            if got.chunk_index != want.chunk_index
                || got.offset != want.offset
                || got.size != want.size
                || got.blake3_hash != want.blake3_hash
                || got.cid != want.cid
                || got.plaintext_blake3_hash.is_none()
            {
                bail!(
                    "the decrypted manifest's chunk {} does not match the ciphertext",
                    want.chunk_index
                );
            }
        }
        Ok(())
    }
}

/// A new random `K_file`.
fn fresh_k_file() -> Zeroizing<[u8; 32]> {
    use rand_core::{OsRng, RngCore};
    let mut k_file = Zeroizing::new([0u8; 32]);
    OsRng.fill_bytes(&mut *k_file);
    k_file
}

/// The owner is not also a recipient, and no recipient appears twice: the
/// chain would refuse the registration after charging its fee.
fn check_spec(spec: &PrivateIngestSpec) -> Result<()> {
    let mut seen = std::collections::BTreeSet::from([spec.owner_l1_address]);
    for r in &spec.recipients {
        if !seen.insert(r.l1_address) {
            bail!(
                "prepare: {} appears twice among the owner and the recipients",
                sum_net::l1_address_base58(&r.l1_address)
            );
        }
    }
    Ok(())
}

/// `dir` must not exist or must be an empty directory.
fn refuse_existing(dir: &Path) -> Result<()> {
    if !dir.exists() || is_empty_dir(dir)? {
        return Ok(());
    }
    match super::Prepared::open(dir) {
        Ok(existing) => bail!(
            "prepare: {} already holds a preparation (root {}). A Private preparation uses a \
             fresh file key each time, so it is never reused for new input: publish that one, \
             or prepare into another directory.",
            dir.display(),
            hex0x(&existing.merkle_root())
        ),
        Err(_) => bail!(
            "prepare: {} exists and is not an empty directory",
            dir.display()
        ),
    }
}

fn access_records(
    spec: &PrivateIngestSpec,
    initial_access: &[AccessEntryV2Mirror],
) -> Vec<AccessRecord> {
    let keys = std::iter::once(spec.owner_x25519_pubkey)
        .chain(spec.recipients.iter().map(|r| r.x25519_pubkey));
    initial_access
        .iter()
        .zip(keys)
        .map(|(entry, key)| AccessRecord {
            address: hex0x(&entry.address),
            x25519_public_key: hex0x(&key),
            expires_at: entry.expires_at,
            key_bundle: hex0x(
                &entry
                    .encrypted_key_bundle
                    .as_ref()
                    .expect("wrap_initial_access gives every entry a bundle")
                    .0,
            ),
        })
        .collect()
}

/// The access list as registration entries: owner first with no expiry,
/// no address twice, every bundle 80 bytes.
fn parse_access(
    descriptor: &PrivateDescriptor,
    owner: [u8; 20],
) -> Result<Vec<AccessEntryV2Mirror>> {
    let mut seen = std::collections::BTreeSet::new();
    let mut entries = Vec::with_capacity(descriptor.access.len());
    for (i, record) in descriptor.access.iter().enumerate() {
        let address: [u8; 20] = parse_hex0x(&record.address, "access address")?;
        let _: [u8; 32] = parse_hex0x(&record.x25519_public_key, "access X25519 key")?;
        let bundle: [u8; 80] = parse_hex0x(&record.key_bundle, "access key bundle")?;
        if !seen.insert(address) {
            bail!("the access list names {} twice", record.address);
        }
        if i == 0 && (address != owner || record.expires_at.is_some()) {
            bail!("the first access entry must be the owner's, with no expiry");
        }
        entries.push(AccessEntryV2Mirror {
            address,
            encrypted_key_bundle: Some(Bundle80(bundle)),
            expires_at: record.expires_at,
        });
    }
    if entries.is_empty() {
        bail!("the access list is empty");
    }
    Ok(entries)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
