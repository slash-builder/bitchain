//! `bitchain unpack <hash> <output_path>` — resolve `<hash>` to a manifest
//! (content-addressed the same way fragments are: `manifests/<hash>.json`
//! under a partition), then walk each entry's fragment tree back into
//! bytes under `<output_path>` (always treated as a directory: entries land
//! at `<output_path>/<entry.path>`, so single- and multi-file manifests
//! reconstruct the same way).

use bitchain::fragment::read_fragment_tree;
use bitchain::{BitchainError, Hash, Manifest, PartitionStore};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct UnpackArgs {
    /// The manifest's content hash (64 hex chars), as printed by `pack`.
    /// A path to a manifest JSON file is also accepted, for working
    /// directly off a manifest you already have on hand.
    pub manifest: String,
    pub store_root: PathBuf,
    /// Defaults to the same "default" partition `pack` uses when
    /// `--partition` is omitted.
    pub partition: Option<String>,
    pub output_dir: PathBuf,
}

/// Load the manifest JSON, also returning the expected manifest content hash
/// when `args.manifest` was supplied as a 64-hex hash so `run` can verify
/// the on-disk file has not been tampered with.
fn load_manifest_json(args: &UnpackArgs) -> bitchain::Result<(String, Option<Hash>)> {
    let looks_like_hash =
        args.manifest.len() == 64 && args.manifest.chars().all(|c| c.is_ascii_hexdigit());
    if looks_like_hash {
        let expected = Hash::from_hex(&args.manifest)?;
        let hex = expected.to_hex();
        // Same implicit "default" partition `pack` uses when `--partition`
        // is omitted, so `bitchain pack x && bitchain unpack <hash> out`
        // works with zero required flags.
        let partition_raw = args.partition.as_deref().unwrap_or("default");
        let partition_id = super::resolve_partition(partition_raw)?;
        let path = args
            .store_root
            .join(partition_id.to_hex())
            .join("manifests")
            .join(format!("{hex}.json"));
        let json = fs::read_to_string(&path).map_err(|e| {
            BitchainError::NotFound(format!(
                "manifest {hex} not found in partition {} ({}): {e}",
                partition_id.to_hex(),
                path.display()
            ))
        })?;
        Ok((json, Some(expected)))
    } else {
        Ok((fs::read_to_string(&args.manifest)?, None))
    }
}

/// Reject Windows-hazardous path segments (NTFS Alternate Data Streams via `:`,
/// trailing `.` or space, and reserved DOS device names). Called during unpack
/// on Windows targets (and unit-tested unconditionally).
#[cfg_attr(not(windows), allow(dead_code))]
fn validate_windows_segment(seg: &str, full_path: &str) -> bitchain::Result<()> {
    if seg.contains(':') {
        return Err(BitchainError::CorruptManifest(format!(
            "manifest entry path contains ':' (disallowed on Windows): {full_path:?}"
        )));
    }
    if seg.ends_with('.') || seg.ends_with(' ') {
        return Err(BitchainError::CorruptManifest(format!(
            "manifest entry path segment ends with '.' or space (disallowed on Windows): {full_path:?}"
        )));
    }
    let stem = seg.split('.').next().unwrap_or(seg);
    let upper = stem.to_ascii_uppercase();
    let is_reserved = matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_reserved {
        return Err(BitchainError::CorruptManifest(format!(
            "manifest entry path uses reserved Windows device name {seg:?}: {full_path:?}"
        )));
    }
    Ok(())
}

/// Validate all manifest entry paths up front before touching the filesystem:
/// rejects invalid/traversal paths, Windows-hazardous segments on Windows,
/// duplicate paths (case-insensitively to prevent clobbering on macOS/Windows),
/// and file/directory prefix collisions within the same manifest.
fn preflight_entry_paths(manifest: &Manifest) -> bitchain::Result<Vec<PathBuf>> {
    let mut validated = Vec::with_capacity(manifest.entries.len());
    let mut seen_files: HashSet<String> = HashSet::with_capacity(manifest.entries.len());
    let mut seen_dirs: HashSet<String> = HashSet::new();

    for entry in &manifest.entries {
        let rel = entry.validated_path()?;
        #[cfg(windows)]
        {
            for seg in entry.path.split('/') {
                validate_windows_segment(seg, &entry.path)?;
            }
        }
        let lower_key = entry.path.to_lowercase();
        if !seen_files.insert(lower_key.clone()) {
            return Err(BitchainError::CorruptManifest(format!(
                "duplicate or case-colliding entry path in manifest: {}",
                entry.path
            )));
        }
        let mut prefix = String::new();
        let parts: Vec<&str> = lower_key.split('/').collect();
        for seg in &parts[..parts.len().saturating_sub(1)] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            seen_dirs.insert(prefix.clone());
        }
        validated.push(rel);
    }

    for entry in &manifest.entries {
        if seen_dirs.contains(&entry.path.to_lowercase()) {
            return Err(BitchainError::CorruptManifest(format!(
                "manifest path collision between file and directory: {}",
                entry.path
            )));
        }
    }
    Ok(validated)
}

/// Prepare and canonicalize `output_dir`, refusing a symlink or non-directory
/// at the output root itself.
///
/// Strips trailing slashes and `.` via `components()` before `symlink_metadata`
/// because POSIX `lstat("link/")` dereferences a trailing-slash symlink.
fn prepare_output_root(output_dir: &Path) -> bitchain::Result<PathBuf> {
    let norm: PathBuf = output_dir.components().collect();
    if norm.as_os_str().is_empty() {
        return Err(BitchainError::CorruptManifest(
            "output directory path must not be empty".into(),
        ));
    }
    match fs::symlink_metadata(&norm) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(BitchainError::CorruptManifest(format!(
                    "refusing to unpack into symlink output directory: {}",
                    output_dir.display()
                )));
            }
            if !meta.is_dir() {
                return Err(BitchainError::CorruptManifest(format!(
                    "output path exists and is not a directory: {}",
                    output_dir.display()
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&norm)?;
        }
        Err(e) => return Err(e.into()),
    }
    Ok(fs::canonicalize(&norm)?)
}

/// Write `data` to `canon_root.join(rel)` without traversing or following
/// symlinks inside `canon_root`.
///
/// Note: using pure `std` (no `openat`/`O_NOFOLLOW` dependency) leaves a narrow
/// local-race window if a concurrent local process swaps a parent directory for
/// a symlink between `symlink_metadata` and `rename`. The final file write uses
/// an exclusively created sibling temp file (`create_new`) plus `rename`, so a
/// pre-existing symlink at the target filename itself is never followed.
fn write_entry_safely(canon_root: &Path, rel: &Path, data: &[u8]) -> bitchain::Result<PathBuf> {
    let file_name = rel.file_name().ok_or_else(|| {
        BitchainError::CorruptManifest(format!("entry path has no file name: {}", rel.display()))
    })?;

    // Walk and create parent directories one component at a time, refusing symlinks.
    let mut cur = canon_root.to_path_buf();
    if let Some(parent) = rel.parent() {
        for comp in parent.components() {
            let Component::Normal(seg) = comp else {
                return Err(BitchainError::CorruptManifest(format!(
                    "invalid parent component in entry path: {}",
                    rel.display()
                )));
            };
            cur.push(seg);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(BitchainError::CorruptManifest(format!(
                            "refusing to traverse symlink inside output directory: {}",
                            cur.display()
                        )));
                    }
                    if !meta.is_dir() {
                        return Err(BitchainError::CorruptManifest(format!(
                            "expected directory inside output directory, found non-directory: {}",
                            cur.display()
                        )));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&cur)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    // Belt-and-suspenders canonical containment check on the final parent directory.
    let canon_parent = fs::canonicalize(&cur)?;
    if !canon_parent.starts_with(canon_root) {
        return Err(BitchainError::CorruptManifest(format!(
            "resolved parent escapes output directory: {}",
            rel.display()
        )));
    }

    let target = canon_parent.join(file_name);
    if let Ok(meta) = fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            return Err(BitchainError::CorruptManifest(format!(
                "refusing to overwrite symlink at target path: {}",
                target.display()
            )));
        }
        if meta.is_dir() {
            return Err(BitchainError::CorruptManifest(format!(
                "refusing to overwrite directory at target path: {}",
                target.display()
            )));
        }
    }

    // Write to an exclusively created sibling temp file (never follows symlinks),
    // then atomically rename into place.
    let pid = std::process::id();
    let mut tmp_path = None;
    let mut tmp_file = None;
    for _ in 0..64 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = canon_parent.join(format!(".bitchain-unpack-{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => {
                tmp_path = Some(candidate);
                tmp_file = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let tmp_path = tmp_path.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate temporary unpack file",
        )
    })?;
    let mut file = tmp_file.expect("file set alongside tmp_path");

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(data)?;
        file.flush()?;
        drop(file);
        #[cfg(windows)]
        {
            if let Ok(meta) = fs::symlink_metadata(&target) {
                if !meta.file_type().is_symlink() && meta.is_file() {
                    fs::remove_file(&target)?;
                }
            }
        }
        fs::rename(&tmp_path, &target)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    Ok(target)
}

/// Reconstruct every entry in the manifest resolved from `args.manifest`,
/// returning the number of files written.
pub fn run(args: UnpackArgs) -> bitchain::Result<usize> {
    let (json, expected_hash) = load_manifest_json(&args)?;
    let manifest = Manifest::from_json(&json)?;
    if let Some(expected) = expected_hash {
        let actual = manifest.content_hash()?;
        if actual != expected {
            return Err(BitchainError::CorruptManifest(format!(
                "manifest content hash mismatch: expected {}, got {}",
                expected.to_hex(),
                actual.to_hex()
            )));
        }
    }
    let entry_paths = preflight_entry_paths(&manifest)?;
    let partition_id = manifest.partition_id()?;
    let store = PartitionStore::open(&args.store_root, partition_id)?;
    let canon_root = prepare_output_root(&args.output_dir)?;

    let mut restored = 0usize;
    for (entry, rel) in manifest.entries.iter().zip(entry_paths.iter()) {
        let root_hash = entry.root_hash()?;
        let data = read_fragment_tree(root_hash, entry.depth, &store)?;
        if data.len() as u64 != entry.uncompressed_len {
            return Err(BitchainError::CorruptManifest(format!(
                "reconstructed length mismatch for {}: expected {}, got {}",
                entry.path,
                entry.uncompressed_len,
                data.len()
            )));
        }

        let target = write_entry_safely(&canon_root, rel, &data)?;
        eprintln!("restored {} ({} bytes)", target.display(), data.len());
        restored += 1;
    }
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitchain::fragment::build_fragment_tree;
    use bitchain::{
        ChunkingProfile, Context, EncryptionMode, ManifestEntry, PartitionId, PartitionSpec,
        RetentionClass, Subject, SubjectKind,
    };

    fn setup_store_with_entries(
        entries: &[(&str, &[u8])],
    ) -> (tempfile::TempDir, PathBuf, PathBuf, PartitionId, Manifest) {
        let tmp = tempfile::tempdir().unwrap();
        let store_root = tmp.path().join("store");
        let partition_id = PartitionId::for_service("unpack-test");
        let spec = PartitionSpec {
            subject: Subject {
                kind: SubjectKind::Service,
                id: "unpack-test".to_string(),
            },
            retention_class: RetentionClass::Standard,
            encryption_mode: EncryptionMode::Plaintext,
            label: None,
        };
        let mut store = PartitionStore::create(&store_root, partition_id, spec).unwrap();
        let profile = ChunkingProfile::default();

        let mut manifest = Manifest::new(partition_id);
        for (path, payload) in entries {
            let tree = build_fragment_tree(payload, &profile, &mut store).unwrap();
            manifest.entries.push(ManifestEntry {
                path: (*path).to_string(),
                context: Context::ANONYMOUS.to_hex(),
                root_hash: tree.root.to_hex(),
                root_type: tree.root_type,
                depth: tree.depth,
                uncompressed_len: tree.uncompressed_len,
                chunking_profile: profile.clone(),
            });
        }
        store.seal_active().unwrap();

        let manifest_path = tmp.path().join("manifest.json");
        fs::write(&manifest_path, manifest.to_json_pretty().unwrap()).unwrap();
        (tmp, store_root, manifest_path, partition_id, manifest)
    }

    #[test]
    fn unpack_roundtrips_nested_files_and_overwrites_regular_file() {
        let (tmp, store_root, manifest_path, _, _) =
            setup_store_with_entries(&[("a/b/hello.txt", b"hello"), ("root.bin", b"world")]);
        let out = tmp.path().join("out");

        let n = run(UnpackArgs {
            manifest: manifest_path.to_string_lossy().into_owned(),
            store_root: store_root.clone(),
            partition: None,
            output_dir: out.clone(),
        })
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(fs::read(out.join("a/b/hello.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(out.join("root.bin")).unwrap(), b"world");

        // Re-unpacking over existing regular files succeeds cleanly.
        let n2 = run(UnpackArgs {
            manifest: manifest_path.to_string_lossy().into_owned(),
            store_root,
            partition: None,
            output_dir: out,
        })
        .unwrap();
        assert_eq!(n2, 2);
    }

    #[test]
    fn unpack_by_hash_verifies_manifest_content_hash() {
        let (tmp, store_root, _, partition_id, mut manifest) =
            setup_store_with_entries(&[("good.txt", b"hello")]);
        let hash = manifest.content_hash().unwrap().to_hex();
        let manifests_dir = store_root.join(partition_id.to_hex()).join("manifests");
        fs::create_dir_all(&manifests_dir).unwrap();
        fs::write(
            manifests_dir.join(format!("{hash}.json")),
            manifest.to_json_pretty().unwrap(),
        )
        .unwrap();

        // Legitimate unpack by hash succeeds (even with uppercase hex input).
        let out_ok = tmp.path().join("out-ok");
        let n = run(UnpackArgs {
            manifest: hash.to_ascii_uppercase(),
            store_root: store_root.clone(),
            partition: Some(partition_id.to_hex()),
            output_dir: out_ok.clone(),
        })
        .unwrap();
        assert_eq!(n, 1);
        assert_eq!(fs::read(out_ok.join("good.txt")).unwrap(), b"hello");

        // Tampering with the stored manifest under that hash fails closed.
        manifest.entries[0].path = "tampered.txt".into();
        fs::write(
            manifests_dir.join(format!("{hash}.json")),
            manifest.to_json_pretty().unwrap(),
        )
        .unwrap();
        let out_bad = tmp.path().join("out-bad");
        assert!(run(UnpackArgs {
            manifest: hash,
            store_root,
            partition: Some(partition_id.to_hex()),
            output_dir: out_bad.clone(),
        })
        .is_err());
        assert!(!out_bad.exists());
    }

    #[test]
    fn unpack_rejects_traversal_before_writing_any_file() {
        let (tmp, store_root, manifest_path, _, _) =
            setup_store_with_entries(&[("ok.txt", b"safe"), ("../escaped.txt", b"pwned")]);
        let out = tmp.path().join("out");

        let res = run(UnpackArgs {
            manifest: manifest_path.to_string_lossy().into_owned(),
            store_root,
            partition: None,
            output_dir: out.clone(),
        });
        assert!(res.is_err());
        assert!(!tmp.path().join("escaped.txt").exists());
        assert!(!out.join("ok.txt").exists());
    }

    #[test]
    fn unpack_rejects_absolute_and_backslash_paths() {
        for bad in ["/tmp/bitchain-evil.txt", "..\\escaped.txt", "C:evil.txt"] {
            let (tmp, store_root, manifest_path, _, _) =
                setup_store_with_entries(&[(bad, b"pwned")]);
            let out = tmp.path().join("out");
            let res = run(UnpackArgs {
                manifest: manifest_path.to_string_lossy().into_owned(),
                store_root,
                partition: None,
                output_dir: out.clone(),
            });
            assert!(res.is_err(), "expected unpack to reject {bad:?}");
            assert!(!out.exists());
        }
    }

    #[test]
    fn unpack_rejects_duplicate_case_and_prefix_colliding_entries() {
        for pair in [
            [("dup.txt", b"one".as_slice()), ("dup.txt", b"two")],
            [("Case.txt", b"one".as_slice()), ("case.txt", b"two")],
            [
                ("clash", b"file".as_slice()),
                ("clash/child.txt", b"nested"),
            ],
            [("DIR/child.txt", b"nested".as_slice()), ("dir", b"file")],
        ] {
            let (tmp, store_root, manifest_path, _, _) = setup_store_with_entries(&pair);
            let out = tmp.path().join("out");
            assert!(
                run(UnpackArgs {
                    manifest: manifest_path.to_string_lossy().into_owned(),
                    store_root,
                    partition: None,
                    output_dir: out.clone(),
                })
                .is_err(),
                "expected collision refusal for {pair:?}"
            );
            assert!(!out.exists());
        }
    }

    #[test]
    fn windows_segment_validator_blocks_ads_trailing_and_dos_names() {
        for bad in [
            "foo.txt:hidden",
            "trailing.",
            "trailing ",
            "CON",
            "con.txt",
            "nul.json",
            "aux",
            "PRN.log",
            "COM1",
            "lpt9.dat",
        ] {
            assert!(
                validate_windows_segment(bad, bad).is_err(),
                "expected Windows validator to reject {bad:?}"
            );
        }
        for good in ["hello.txt", "console.txt", "null.json", "com10.bin"] {
            assert!(
                validate_windows_segment(good, good).is_ok(),
                "expected Windows validator to accept {good:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn unpack_rejects_symlink_dir_target_and_output_root_including_trailing_slash() {
        use std::os::unix::fs::symlink;

        // 1. Symlinked subdirectory inside output_dir
        let (tmp, store_root, manifest_path, _, _) =
            setup_store_with_entries(&[("sub/pwn.txt", b"bad")]);
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        symlink(&outside, out.join("sub")).unwrap();

        assert!(run(UnpackArgs {
            manifest: manifest_path.to_string_lossy().into_owned(),
            store_root: store_root.clone(),
            partition: None,
            output_dir: out,
        })
        .is_err());
        assert!(!outside.join("pwn.txt").exists());

        // 2. Symlinked target file inside output_dir
        let (tmp2, store_root2, manifest_path2, _, _) =
            setup_store_with_entries(&[("victim.txt", b"overwritten")]);
        let outside2 = tmp2.path().join("outside");
        fs::create_dir(&outside2).unwrap();
        let victim = outside2.join("real.txt");
        fs::write(&victim, b"intact").unwrap();
        let out2 = tmp2.path().join("out");
        fs::create_dir(&out2).unwrap();
        symlink(&victim, out2.join("victim.txt")).unwrap();

        assert!(run(UnpackArgs {
            manifest: manifest_path2.to_string_lossy().into_owned(),
            store_root: store_root2,
            partition: None,
            output_dir: out2,
        })
        .is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"intact");

        // 3. Symlinked output_dir itself (both bare and with trailing slash /.)
        let (tmp3, store_root3, manifest_path3, _, _) =
            setup_store_with_entries(&[("a.txt", b"payload")]);
        let outside3 = tmp3.path().join("outside");
        fs::create_dir(&outside3).unwrap();
        let out_link = tmp3.path().join("out-link");
        symlink(&outside3, &out_link).unwrap();

        for variant in [
            out_link.clone(),
            PathBuf::from(format!("{}/", out_link.display())),
            PathBuf::from(format!("{}/.", out_link.display())),
        ] {
            assert!(
                run(UnpackArgs {
                    manifest: manifest_path3.to_string_lossy().into_owned(),
                    store_root: store_root3.clone(),
                    partition: None,
                    output_dir: variant.clone(),
                })
                .is_err(),
                "expected refusal for symlink output_dir {}",
                variant.display()
            );
        }
        assert!(!outside3.join("a.txt").exists());
    }
}
