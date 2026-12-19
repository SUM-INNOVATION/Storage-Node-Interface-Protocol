//! Private files prepared offline and published later, against the same
//! in-process chain and network: what is on disk, the refusals, the kill
//! matrix, and decryption of what the archives received.

use sum_crypto::{decrypt_chunk, decrypt_manifest, x25519_keypair_from_ed25519_seed};
use zeroize::Zeroizing;

use super::*;
use crate::ingest_v2::{
    PRIVATE_PLAINTEXT_CHUNK_SIZE, PrivateIngestSpec, PrivateRecipient, encrypt_private_into,
};

const RECIPIENT_SEED: [u8; 32] = [11; 32];
/// A known file key, so the tests can look for it on disk.
const TEST_K_FILE: [u8; 32] = [
    0x3c, 0x91, 0x5e, 0x07, 0xd2, 0x48, 0xaf, 0x16, 0x6b, 0xe0, 0x29, 0x84, 0x1d, 0xc7, 0x72, 0x5a,
    0x93, 0x0e, 0xb4, 0x61, 0xf8, 0x2d, 0x47, 0xc9, 0x15, 0xa6, 0x7e, 0x33, 0xd0, 0x8b, 0x54, 0xef,
];

fn x25519_public(seed: [u8; 32]) -> [u8; 32] {
    x25519_keypair_from_ed25519_seed(&seed).1
}

/// The owner, and one recipient whose access expires at height 500.
fn spec() -> PrivateIngestSpec {
    PrivateIngestSpec {
        owner_l1_address: addr_of(OWNER_SEED),
        owner_x25519_pubkey: x25519_public(OWNER_SEED),
        recipients: vec![PrivateRecipient {
            l1_address: addr_of(RECIPIENT_SEED),
            x25519_pubkey: x25519_public(RECIPIENT_SEED),
            expires_at: Some(500),
        }],
    }
}

fn prepare_private_in(tmp: &tempfile::TempDir, name: &str, salt: u8) -> PreparedPrivate {
    PreparedPrivate::create(
        &tmp.path().join(name),
        "clip.bin",
        &data(salt),
        &spec(),
        Zeroizing::new(TEST_K_FILE),
    )
    .unwrap()
}

fn prepare_private(tmp: &tempfile::TempDir) -> PreparedPrivate {
    prepare_private_in(tmp, "prepared", 1)
}

/// Every regular file under `dir`, recursively, with its contents.
fn all_files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(all_files(&path));
        } else {
            out.push((path.clone(), fs::read(&path).unwrap()));
        }
    }
    out
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Decrypt what the archives received with the key `seed`'s account
/// unwraps from its entry in the chain's access list, and compare it with
/// the plaintext.
fn assert_decrypts(world: &World, root: &[u8; 32], seed: [u8; 32], plaintext: &[u8]) {
    let s = world.state();
    let row = s.files.get(&hex0x(root)).expect("registered");
    assert!(row.visibility.is_private());
    let addr = addr_of(seed);
    let entry = row
        .access_list
        .iter()
        .find(|e| e.address == l1_address_base58(&addr))
        .expect("an access entry");
    let bundle: [u8; 80] =
        parse_hex0x(entry.encrypted_key_bundle.as_ref().unwrap(), "bundle").unwrap();
    let secret = Zeroizing::new(x25519_keypair_from_ed25519_seed(&seed).0);
    let k_file = Zeroizing::new(sum_crypto::unwrap_for_self(&bundle, &secret, &addr).unwrap());

    let manifests: BTreeSet<&Vec<u8>> = s.manifest_bytes.values().collect();
    assert_eq!(manifests.len(), 1, "every archive holds the same manifest");
    let cbor = decrypt_manifest(&k_file, manifests.first().unwrap()).unwrap();
    let manifest: DataManifest = ciborium::de::from_reader(cbor.as_slice()).unwrap();
    assert_eq!(manifest.merkle_root, *root);
    assert_eq!(manifest.file_name, "clip.bin");
    let mut recovered = Vec::new();
    for i in 0..manifest.chunk_count {
        let ct = s.chunk_bytes.get(&i).expect("chunk pushed");
        assert_eq!(
            *blake3::hash(ct).as_bytes(),
            manifest.chunks[i as usize].blake3_hash
        );
        recovered.extend(decrypt_chunk(&k_file, i, ct).unwrap());
    }
    assert_eq!(
        recovered, plaintext,
        "decrypted bytes differ from the input"
    );
}

// ── Preparation ─────────────────────────────────────────────────────────────

#[test]
fn a_private_preparation_holds_no_plaintext_and_no_file_key() {
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare_private(&tmp);
    let plaintext = data(1);

    let files = all_files(prepared.dir());
    let mut names: Vec<String> = files
        .iter()
        .map(|(p, _)| {
            p.strip_prefix(prepared.dir())
                .unwrap()
                .display()
                .to_string()
        })
        .collect();
    names.sort();
    assert_eq!(names, ["ciphertext.bin", "manifest.enc", "prepared.json"]);
    let file_hash = blake3::hash(&plaintext);
    let first_chunk_hash = blake3::hash(&plaintext[..PRIVATE_PLAINTEXT_CHUNK_SIZE]);
    for (path, bytes) in &files {
        let at = path.display();
        assert!(!contains(bytes, &TEST_K_FILE), "{at} holds the file key");
        assert!(
            !contains(bytes, hex::encode(TEST_K_FILE).as_bytes()),
            "{at} holds the file key in hex"
        );
        for offset in [0, 4096, 1_048_560, 2_097_152, FILE_LEN - 64] {
            assert!(
                !contains(bytes, &plaintext[offset..offset + 64]),
                "{at} holds plaintext from offset {offset}"
            );
        }
        for hash in [file_hash, first_chunk_hash] {
            assert!(
                !contains(bytes, hash.as_bytes()),
                "{at} holds a plaintext hash"
            );
            assert!(
                !contains(bytes, hash.to_hex().as_bytes()),
                "{at} holds a plaintext hash in hex"
            );
        }
        assert!(!contains(bytes, b"clip.bin"), "{at} holds the file name");
    }

    // The ciphertext is exactly the encryption under the file key used, and
    // the descriptor describes it.
    let mut expected = Vec::new();
    let encrypted = encrypt_private_into(
        &plaintext,
        "clip.bin".into(),
        &Zeroizing::new(TEST_K_FILE),
        &mut expected,
    )
    .unwrap();
    assert_eq!(
        fs::read(prepared.dir().join("ciphertext.bin")).unwrap(),
        expected
    );
    assert_eq!(prepared.merkle_root(), encrypted.manifest.merkle_root);
    assert_eq!(prepared.plaintext_size_bytes(), FILE_LEN as u64);
    assert_eq!(prepared.stored_size_bytes(), encrypted.stored_size_bytes);
    assert_eq!(prepared.chunk_count(), CHUNKS);
    assert_eq!(
        prepared.access_addresses(),
        [addr_of(OWNER_SEED), addr_of(RECIPIENT_SEED)]
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(prepared.dir()), 0o700);
        for (path, _) in &files {
            assert_eq!(mode(path), 0o600, "{}", path.display());
        }
    }
}

#[test]
fn private_preparation_from_a_file_and_from_bytes_agree() {
    let tmp = tempfile::tempdir().unwrap();
    let src_dir = tempfile::tempdir().unwrap();
    let src = src_dir.path().join("clip.bin");
    fs::write(&src, data(1)).unwrap();

    let a = PreparedPrivate::create_from_file(&src, &spec(), &tmp.path().join("a")).unwrap();
    let b =
        PreparedPrivate::create_from_bytes("clip.bin", &data(1), &spec(), &tmp.path().join("b"))
            .unwrap();
    // A fresh file key each time: different ciphertexts and roots.
    assert_ne!(a.merkle_root(), b.merkle_root());
    for p in [&a, &b] {
        assert_eq!(p.plaintext_size_bytes(), FILE_LEN as u64);
        assert_eq!(p.chunk_count(), CHUNKS);
        let unsealed = p.unseal(&OWNER_SEED, addr_of(OWNER_SEED)).unwrap();
        assert_eq!(unsealed.manifest.file_name, "clip.bin");
        assert_eq!(
            unsealed.manifest.file_hash,
            *blake3::hash(&data(1)).as_bytes()
        );
    }
    // The source is read in place, never copied into the directory.
    assert!(!a.dir().join("payload").exists());
}

#[test]
fn a_private_preparation_detects_changes() {
    let changed = |name: &str, edit: &dyn Fn(&mut Vec<u8>)| {
        let tmp = tempfile::tempdir().unwrap();
        let p = prepare_private(&tmp);
        let path = p.dir().join(name);
        let mut bytes = fs::read(&path).unwrap();
        edit(&mut bytes);
        fs::write(&path, bytes).unwrap();
        let reopened = PreparedPrivate::open(p.dir());
        let unsealed = reopened
            .as_ref()
            .ok()
            .map(|r| r.unseal(&OWNER_SEED, addr_of(OWNER_SEED)).map(|_| ()));
        (reopened.map(|_| ()), unsealed, tmp)
    };
    let text_edit = |from: &'static str, to: &'static str| {
        move |b: &mut Vec<u8>| {
            let s = String::from_utf8(b.clone()).unwrap();
            assert!(s.contains(from), "{from:?} not in {s}");
            *b = s.replacen(from, to, 1).into_bytes();
        }
    };

    let (open, _, _tmp) = changed("ciphertext.bin", &|b| b[1_048_577] ^= 1);
    let err = format!("{:#}", open.unwrap_err());
    assert!(err.contains("the ciphertext does not match"), "{err}");

    let (open, _, _tmp) = changed("manifest.enc", &|b| b[0] ^= 1);
    let err = format!("{:#}", open.unwrap_err());
    assert!(err.contains("manifest.enc does not match"), "{err}");

    let (open, _, _tmp) = changed(
        "prepared.json",
        &text_edit("\"version\": 1", "\"version\": 2"),
    );
    let err = format!("{:#}", open.unwrap_err());
    assert!(err.contains("version 2"), "{err}");

    // A changed expiry keeps the descriptor well formed, so opening it
    // without a key succeeds; the seal refuses it at publication.
    let (open, unseal, _tmp) = changed(
        "prepared.json",
        &text_edit("\"expires_at\": 500", "\"expires_at\": 900"),
    );
    open.unwrap();
    let err = format!("{:#}", unseal.unwrap().unwrap_err());
    assert!(err.contains("its seal does not match"), "{err}");

    // A changed owner bundle does not open.
    let tmp = tempfile::tempdir().unwrap();
    let p = prepare_private(&tmp);
    let path = p.dir().join(DESCRIPTOR_FILE);
    let text = String::from_utf8(fs::read(&path).unwrap()).unwrap();
    let descriptor: serde_json::Value = serde_json::from_str(&text).unwrap();
    let bundle = descriptor["access"][0]["key_bundle"].as_str().unwrap();
    let flipped = format!(
        "{}{}",
        &bundle[..bundle.len() - 1],
        if bundle.ends_with('0') { '1' } else { '0' }
    );
    fs::write(&path, text.replacen(bundle, &flipped, 1)).unwrap();
    let reopened = PreparedPrivate::open(p.dir()).unwrap();
    let err = format!(
        "{:#}",
        reopened
            .unseal(&OWNER_SEED, addr_of(OWNER_SEED))
            .unwrap_err()
    );
    assert!(
        err.contains("does not open with this account's key"),
        "{err}"
    );

    // Another account cannot open it.
    let tmp = tempfile::tempdir().unwrap();
    let p = prepare_private(&tmp);
    let err = format!(
        "{:#}",
        p.unseal(&OTHER_SEED, addr_of(OTHER_SEED)).unwrap_err()
    );
    assert!(err.contains("prepared for the owner"), "{err}");
}

#[test]
fn private_preparation_refuses_reuse_bad_input_and_repeated_readers() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("prepared");
    let first = prepare_private_in(&tmp, "prepared", 1);

    // Never reused, not even for the same input.
    let err = PreparedPrivate::create_from_bytes("clip.bin", &data(1), &spec(), &dir).unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("already holds a preparation"), "{err}");
    assert!(err.contains(&hex0x(&first.merkle_root())), "{err}");
    let tmp_public = tempfile::tempdir().unwrap();
    let public = prepare(&tmp_public, 1);
    let err = PreparedPrivate::create_from_bytes("clip.bin", &data(1), &spec(), public.dir())
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("already holds a preparation"),
        "{err:#}"
    );

    let empty = tmp.path().join("empty");
    fs::create_dir(&empty).unwrap();
    PreparedPrivate::create_from_bytes("clip.bin", &data(1), &spec(), &empty).unwrap();

    let busy = tmp.path().join("busy");
    fs::create_dir(&busy).unwrap();
    fs::write(busy.join("notes.txt"), b"x").unwrap();
    let err = PreparedPrivate::create_from_bytes("clip.bin", &data(1), &spec(), &busy).unwrap_err();
    assert!(
        format!("{err:#}").contains("not an empty directory"),
        "{err:#}"
    );

    let fresh = tmp.path().join("fresh");
    let err = PreparedPrivate::create_from_bytes("clip.bin", b"", &spec(), &fresh).unwrap_err();
    assert!(format!("{err:#}").contains("is empty"), "{err:#}");
    for name in ["", "..", "a/b", "../clip.bin"] {
        assert!(
            PreparedPrivate::create_from_bytes(name, b"x", &spec(), &fresh).is_err(),
            "{name:?}"
        );
    }
    let mut repeated = spec();
    repeated.recipients.push(repeated.recipients[0].clone());
    let err = PreparedPrivate::create_from_bytes("clip.bin", b"x", &repeated, &fresh).unwrap_err();
    assert!(format!("{err:#}").contains("appears twice"), "{err:#}");
    let mut owner_again = spec();
    owner_again.recipients[0].l1_address = addr_of(OWNER_SEED);
    let err =
        PreparedPrivate::create_from_bytes("clip.bin", b"x", &owner_again, &fresh).unwrap_err();
    assert!(format!("{err:#}").contains("appears twice"), "{err:#}");

    // Nothing partial is left behind by any refusal.
    let mut names: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["busy", "empty", "prepared"]);
}

#[test]
fn an_interrupted_private_preparation_leaves_no_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("prepared");
    // Wrapping to a low-order X25519 key fails after the ciphertext was
    // written to the staging directory: preparation stops midway.
    let mut bad = spec();
    bad.recipients[0].x25519_pubkey = [0; 32];
    let err = PreparedPrivate::create_from_bytes("clip.bin", &data(1), &bad, &dir).unwrap_err();
    assert!(format!("{err:#}").contains("wrap K_file"), "{err:#}");
    assert!(!dir.exists());
    assert_eq!(
        fs::read_dir(tmp.path()).unwrap().count(),
        0,
        "no staging left"
    );

    // A killed preparation leaves its staging directory (never `dir`);
    // preparing again is unaffected by it.
    let stale = tmp.path().join(".sum-prepare-killed");
    fs::create_dir(&stale).unwrap();
    fs::write(stale.join("ciphertext.bin"), b"partial").unwrap();
    let prepared = PreparedPrivate::create_from_bytes("clip.bin", &data(1), &spec(), &dir).unwrap();
    PreparedPrivate::open(prepared.dir()).unwrap();
}

// ── Publication ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_private_publication_registers_the_bundles_and_decrypts() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare_private(&tmp);

    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    let IngestOutcome::Activated {
        merkle_root,
        manifest,
        register_tx_hash,
        ..
    } = &outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(*merkle_root, prepared.merkle_root());
    assert_eq!(manifest.file_name, "clip.bin");
    assert_eq!(manifest.total_size_bytes, FILE_LEN as u64);
    assert_eq!(
        *register_tx_hash,
        recorded_in(prepared.dir(), JournaledTx::Register, 0).tx_hash
    );
    assert_published_once(&world, merkle_root, "private", 0);

    // The chain row carries the prepared access list, owner first.
    let descriptor: serde_json::Value =
        serde_json::from_slice(&fs::read(prepared.dir().join(DESCRIPTOR_FILE)).unwrap()).unwrap();
    {
        let s = world.state();
        let row = s.files.get(&hex0x(merkle_root)).unwrap();
        assert_eq!(row.stored_size_bytes, prepared.stored_size_bytes());
        assert_eq!(row.plaintext_size_bytes, FILE_LEN as u64);
        assert_eq!(row.access_list.len(), 2);
        for (entry, record) in row
            .access_list
            .iter()
            .zip(descriptor["access"].as_array().unwrap())
        {
            assert_eq!(
                entry.encrypted_key_bundle.as_deref(),
                record["key_bundle"].as_str()
            );
            assert_eq!(entry.expires_at, record["expires_at"].as_u64());
        }
        // Archives received the prepared encrypted manifest, never a
        // plaintext one.
        let enc = fs::read(prepared.dir().join("manifest.enc")).unwrap();
        assert!(s.manifest_bytes.values().all(|m| *m == enc));
    }
    // The owner and the recipient can each read it back.
    assert_decrypts(&world, merkle_root, OWNER_SEED, &data(1));
    assert_decrypts(&world, merkle_root, RECIPIENT_SEED, &data(1));

    let sends = world.state().sends.len();
    let again = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert!(
        matches!(again, IngestOutcome::ActivatedOnChain { .. }),
        "{again:?}"
    );
    assert_eq!(world.state().sends.len(), sends);
}

#[tokio::test]
async fn a_private_publication_resumes_after_a_kill_at_every_step() {
    let traps = [
        Trap::BeforeAccept(JournaledTx::Register),
        Trap::AfterExecute(JournaledTx::Register),
        Trap::ChunkPush(0),
        Trap::ChunkPush(7),
        Trap::ManifestPush(2),
        Trap::Coverage(0),
        Trap::BeforeAccept(JournaledTx::Activate),
        Trap::AfterExecute(JournaledTx::Activate),
    ];
    for trap in traps {
        let tmp = tempfile::tempdir().unwrap();
        let prepared = prepare_private(&tmp);
        let (world, at_kill, outcome) = kill_and_resume_dir(trap, prepared.dir()).await;
        let label = format!("{trap:?}");
        match trap {
            Trap::BeforeAccept(JournaledTx::Register) => {
                assert!(
                    matches!(outcome, IngestOutcome::Activated { .. }),
                    "{label}: {outcome:?}"
                );
                let sends = world.state().sends_of(JournaledTx::Register);
                assert_eq!(sends.len(), 2, "{label}");
                assert_eq!(
                    sends[0], sends[1],
                    "{label}: the recorded bytes, sent again"
                );
            }
            Trap::AfterExecute(JournaledTx::Activate) => {
                assert!(
                    matches!(outcome, IngestOutcome::ActivatedOnChain { .. }),
                    "{label}: {outcome:?}"
                );
                assert_eq!(world.state().sends.len(), at_kill.sends, "{label}");
            }
            _ => assert!(
                matches!(outcome, IngestOutcome::ResumedActivated { .. }),
                "{label}: {outcome:?}"
            ),
        }
        if trap == Trap::ChunkPush(7) {
            // Only the chunks the chain reported missing were pushed again.
            let s = world.state();
            assert_eq!(
                s.chunk_pushes.len() - at_kill.chunk_pushes,
                at_kill.missing.len() * usize::from(ARCHIVES),
                "{label}"
            );
        }
        assert_decrypts(&world, &prepared.merkle_root(), OWNER_SEED, &data(1));
    }
}

#[tokio::test]
async fn a_private_preparation_is_refused_by_another_account_and_on_a_mismatched_row() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare_private(&tmp);

    let outcome = publish_done(&world, OTHER_SEED, prepared.dir()).await;
    let IngestOutcome::Failed { source, .. } = &outcome else {
        panic!("{outcome:?}");
    };
    assert!(
        format!("{source:#}").contains("prepared for the owner"),
        "{source:#}"
    );
    assert!(
        !prepared.dir().join(JOURNAL_DIR).exists(),
        "nothing journaled"
    );

    // The root registered as Public (by this account) is refused.
    let root_hex = hex0x(&prepared.merkle_root());
    world.state().files.insert(
        root_hex.clone(),
        StorageFileInfoV2 {
            merkle_root: root_hex,
            owner: l1_address_base58(&addr_of(OWNER_SEED)),
            plaintext_size_bytes: FILE_LEN as u64,
            stored_size_bytes: prepared.stored_size_bytes(),
            chunk_count: CHUNKS,
            fee_pool: DEPOSIT,
            created_at: 90,
            activated_at_height: None,
            abandoned_at_height: None,
            assignment_height: 90,
            visibility: VisibilityV2::PUBLIC,
            lifecycle: LifecycleV2::PENDING,
            access_list: vec![],
        },
    );
    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    let IngestOutcome::Failed { source, .. } = &outcome else {
        panic!("{outcome:?}");
    };
    assert!(
        format!("{source:#}").contains("registered on chain as Public"),
        "{source:#}"
    );
    let s = world.state();
    assert!(s.sends.is_empty());
    assert!(s.chunk_pushes.is_empty());
    assert!(s.manifest_pushes.is_empty());
}

#[tokio::test]
async fn a_tampered_private_preparation_sends_nothing() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare_private(&tmp);
    let path = prepared.dir().join(DESCRIPTOR_FILE);
    let text = String::from_utf8(fs::read(&path).unwrap()).unwrap();
    fs::write(
        &path,
        text.replacen("\"expires_at\": 500", "\"expires_at\": null", 1),
    )
    .unwrap();

    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    let IngestOutcome::Failed { source, .. } = &outcome else {
        panic!("{outcome:?}");
    };
    assert!(
        format!("{source:#}").contains("its seal does not match"),
        "{source:#}"
    );
    assert!(world.state().sends.is_empty());
}
