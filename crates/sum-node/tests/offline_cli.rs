//! `sum-node prepare-offline`, `publish` and `publish-recover` at the
//! process boundary, without a chain (SNIP #57): preparation of both
//! visibilities, a preparation killed at a random point, and the errors
//! before any outcome. Publication and recovery against a chain are in the
//! local-mirror suite (`e2e_mirror.rs`, `offline_publication`), and in
//! process in `ingest_v2::offline`'s tests.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use sum_node::client::{Prepared, PreparedPrivate, PreparedPublic};

/// Test-only seeds, generated here; never funded or registered anywhere.
const OWNER_SEED: [u8; 32] = [0x42; 32];
const RECIPIENT_SEED: [u8; 32] = [0x43; 32];

fn command(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_sum-node"));
    cmd.env_clear();
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    // Nothing listens here: a command that reached the chain would fail.
    cmd.args(["--rpc-url", "http://127.0.0.1:9"]);
    cmd.args(args);
    cmd
}

fn sum_node(args: &[&str]) -> Output {
    command(args).output().expect("spawn sum-node")
}

fn line(out: &Output, key: &str) -> Option<String> {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix(key).map(|v| v.trim().to_string()))
}

fn key_file(dir: &Path, seed: [u8; 32]) -> PathBuf {
    let path = dir.join("owner.seed.hex");
    std::fs::write(&path, format!("{}\n", hex::encode(seed))).unwrap();
    path
}

fn address_of(seed: [u8; 32]) -> String {
    let keypair = sum_net::identity::keypair_from_seed(&seed).unwrap();
    sum_net::identity::l1_address_base58(&sum_net::identity::l1_address_from_keypair(&keypair))
}

fn party(seed: [u8; 32]) -> String {
    let (_, public) = sum_crypto::x25519_keypair_from_ed25519_seed(&seed);
    format!("{}:{}", address_of(seed), hex::encode(public))
}

fn payload(dir: &Path, len: usize) -> (PathBuf, Vec<u8>) {
    let data: Vec<u8> = (0..len)
        .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[1])
        .collect();
    let path = dir.join("clip.bin");
    std::fs::write(&path, &data).unwrap();
    (path, data)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn prepare_offline_public_prints_the_root_and_is_deterministic() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, _) = payload(tmp.path(), 1_048_576 + 7);
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let out_a = sum_node(&[
        "prepare-offline",
        src.to_str().unwrap(),
        "--out",
        a.to_str().unwrap(),
    ]);
    assert_eq!(out_a.status.code(), Some(0), "{out_a:?}");
    let out_b = sum_node(&[
        "prepare-offline",
        src.to_str().unwrap(),
        "--out",
        b.to_str().unwrap(),
    ]);
    assert_eq!(out_b.status.code(), Some(0), "{out_b:?}");
    let root = line(&out_a, "merkle_root:").unwrap();
    assert_eq!(line(&out_b, "merkle_root:").unwrap(), root);
    assert_eq!(line(&out_a, "visibility:").as_deref(), Some("public"));
    let prepared = PreparedPublic::open(&a).unwrap();
    assert_eq!(format!("0x{}", hex::encode(prepared.merkle_root())), root);

    // Preparing again into the same directory returns the same root.
    let again = sum_node(&[
        "prepare-offline",
        src.to_str().unwrap(),
        "--out",
        a.to_str().unwrap(),
    ]);
    assert_eq!(again.status.code(), Some(0), "{again:?}");
    assert_eq!(line(&again, "merkle_root:").unwrap(), root);

    // Recipients are for Private files only.
    let c = tmp.path().join("c");
    let out = sum_node(&[
        "prepare-offline",
        src.to_str().unwrap(),
        "--out",
        c.to_str().unwrap(),
        "--recipient",
        &party(RECIPIENT_SEED),
    ]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(!c.exists());
}

#[test]
fn prepare_offline_private_writes_no_plaintext_and_is_never_reused() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, data) = payload(tmp.path(), 2 * 1_048_576 + 99);
    let key = key_file(tmp.path(), OWNER_SEED);

    // The owner derived from --key-file (public keys only).
    let derived = tmp.path().join("derived");
    let out = sum_node(&[
        "--key-file",
        key.to_str().unwrap(),
        "prepare-offline",
        src.to_str().unwrap(),
        "--out",
        derived.to_str().unwrap(),
        "--visibility",
        "private",
        "--recipient",
        &format!("{}:900", party(RECIPIENT_SEED)),
    ]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(line(&out, "visibility:").as_deref(), Some("private"));
    assert_eq!(line(&out, "owner:"), Some(address_of(OWNER_SEED)));
    let prepared = PreparedPrivate::open(&derived).unwrap();
    assert_eq!(
        line(&out, "merkle_root:").unwrap(),
        format!("0x{}", hex::encode(prepared.merkle_root()))
    );
    assert_eq!(prepared.access_addresses().len(), 2);
    for entry in std::fs::read_dir(&derived).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        for offset in [0, 1_048_576, data.len() - 64] {
            assert!(
                !contains(&bytes, &data[offset..offset + 64]),
                "plaintext on disk"
            );
        }
        assert!(!contains(&bytes, &OWNER_SEED), "the key on disk");
    }

    // The owner given explicitly: no key file at all.
    let explicit = tmp.path().join("explicit");
    let out = sum_node(&[
        "prepare-offline",
        src.to_str().unwrap(),
        "--out",
        explicit.to_str().unwrap(),
        "--visibility",
        "private",
        "--owner",
        &party(OWNER_SEED),
    ]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(line(&out, "owner:"), Some(address_of(OWNER_SEED)));
    // A fresh file key each time.
    assert_ne!(
        PreparedPrivate::open(&explicit).unwrap().merkle_root(),
        prepared.merkle_root()
    );

    // Never reused for new input.
    let out = sum_node(&[
        "prepare-offline",
        src.to_str().unwrap(),
        "--out",
        explicit.to_str().unwrap(),
        "--visibility",
        "private",
        "--owner",
        &party(OWNER_SEED),
    ]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("already holds a preparation"),
        "{out:?}"
    );

    // Without an owner or a key file, nothing is written.
    let none = tmp.path().join("none");
    let out = sum_node(&[
        "prepare-offline",
        src.to_str().unwrap(),
        "--out",
        none.to_str().unwrap(),
        "--visibility",
        "private",
    ]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(!none.exists());
}

/// Start a preparation of a large file and kill it (SIGKILL on Unix) after
/// `after`. The target directory is then absent or complete, never partial.
fn kill_preparation(args: &[&str], out: &Path, after: Duration) -> Option<Prepared> {
    let mut child: Child = command(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sum-node");
    std::thread::sleep(after);
    let _ = child.kill();
    let _ = child.wait();
    if out.exists() {
        Some(Prepared::open(out).unwrap_or_else(|e| {
            panic!(
                "a killed preparation left a partial {}: {e:#}",
                out.display()
            )
        }))
    } else {
        None
    }
}

#[test]
fn a_killed_preparation_leaves_no_partial_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, _) = payload(tmp.path(), 16 * 1_048_576);
    let src = src.to_str().unwrap().to_string();
    for (i, ms) in [0u64, 15, 60, 250].into_iter().enumerate() {
        let public = tmp.path().join(format!("public-{i}"));
        let args = ["prepare-offline", &src, "--out", public.to_str().unwrap()];
        kill_preparation(&args, &public, Duration::from_millis(ms));
        // Preparing again completes; a completed one gives the same root.
        let out = sum_node(&args);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        PreparedPublic::open(&public).unwrap();

        let private = tmp.path().join(format!("private-{i}"));
        let owner = party(OWNER_SEED);
        let args = [
            "prepare-offline",
            &src,
            "--out",
            private.to_str().unwrap(),
            "--visibility",
            "private",
            "--owner",
            &owner,
        ];
        match kill_preparation(&args, &private, Duration::from_millis(ms)) {
            // It finished before the kill: that preparation stands.
            Some(_) => {}
            None => {
                let out = sum_node(&args);
                assert_eq!(out.status.code(), Some(0), "{out:?}");
            }
        }
        PreparedPrivate::open(&private).unwrap();
    }
    // What a kill leaves is only staging directories, readable by the
    // owner alone.
    for entry in std::fs::read_dir(tmp.path()).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if name.starts_with(".sum-prepare-") {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "{name}");
            }
        } else {
            assert!(
                ["clip.bin"].contains(&name.as_str())
                    || name.starts_with("public-")
                    || name.starts_with("private-"),
                "{name}"
            );
        }
    }
}

#[test]
fn publish_and_publish_recover_fail_before_any_outcome_without_their_inputs() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("missing");

    let out = sum_node(&["publish", missing.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("--key-file"));
    assert!(line(&out, "lifecycle:").is_none());

    let out = sum_node(&[
        "publish-recover",
        missing.to_str().unwrap(),
        "--kind",
        "settle",
    ]);
    assert_eq!(out.status.code(), Some(2), "a usage error: {out:?}");

    let key = key_file(tmp.path(), OWNER_SEED);
    let out = sum_node(&[
        "--key-file",
        key.to_str().unwrap(),
        "publish-recover",
        missing.to_str().unwrap(),
        "--kind",
        "register",
    ]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(line(&out, "verdict:").is_none());
}
