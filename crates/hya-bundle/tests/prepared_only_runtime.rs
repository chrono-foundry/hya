//! Prepared-only runtime verification (CHR-51): verifies `hya-bundle` decodes
//! pre-prepared `.hyabundle` archives without any source preparer hook registered,
//! fails closed on un-prepared or tampered archives, and enforces the 128 MiB
//! archive size cap before reading files into memory.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::io::Cursor;

use hya_bundle::{
    BundleError, BundleSource, FirstPartySource, PREPARED_ARCHIVE_ENTRY, PUBLIC_PACKAGE_MAX_BYTES,
    SourceFile, has_source_preparer, load_first_party, read_public_package,
};
use hya_bundle_prepare::package_closure_with_prepared;
use sevenz_rust2::{ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod};

fn copy_archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).expect("writer");
    writer.set_encrypt_header(false);
    writer.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::COPY)]);
    for (name, bytes) in entries {
        writer
            .push_archive_entry(ArchiveEntry::new_file(name), Some(Cursor::new(*bytes)))
            .expect("push entry");
    }
    writer.finish().expect("finish").into_inner()
}

fn sample_source() -> BundleSource {
    BundleSource::new(
        "runtime-only",
        vec![
            SourceFile::new(
                "bundle.yaml",
                br#"kind: Bundle
schema_version: 2
identity:
  id: hya/core-skills
  version: 1.0.0
  publisher: hya
resources:
  skills:
    - id: sample
      path: skills/sample/SKILL.md
"#,
            ),
            SourceFile::new(
                "skills/sample/SKILL.md",
                b"---\nname: sample\ndescription: sample skill\n---\nBody.\n".as_slice(),
            ),
        ],
    )
}

#[test]
fn prepared_archive_decodes_without_source_preparer_hook_and_rejects_tampering() {
    assert!(
        !has_source_preparer(),
        "prepared_only_runtime must run with no source preparer hook registered"
    );

    let source = sample_source();
    let (prepared, closure) = package_closure_with_prepared(&source).expect("prepare");
    let mut entries: Vec<(&str, &[u8])> = Vec::with_capacity(closure.len() + 1);
    entries.push((PREPARED_ARCHIVE_ENTRY, prepared.bytes()));
    entries.extend(closure.iter().map(|f| (f.path(), f.bytes())));
    entries.sort_by_key(|(path, _)| *path);
    let archive = copy_archive(&entries);

    // 1. Valid pre-prepared archive decodes cleanly with zero source preparer hook.
    let (decoded, files) = read_public_package(&archive).expect("decode prepared archive");
    assert_eq!(decoded.digest(), prepared.digest());
    assert_eq!(files.len(), closure.len());
    assert!(files.iter().all(|f| f.path() != PREPARED_ARCHIVE_ENTRY));

    // 2. Source-only archive without `.hya-prepared.json` fails closed without hook.
    let source_only_entries: Vec<(&str, &[u8])> =
        closure.iter().map(|f| (f.path(), f.bytes())).collect();
    let source_only = copy_archive(&source_only_entries);
    assert!(matches!(
        read_public_package(&source_only),
        Err(BundleError::InvalidPackageFormat)
    ));

    // 3. Tampered resource bytes inside a pre-prepared archive are rejected.
    let mut tampered_entries: Vec<(&str, &[u8])> = vec![(PREPARED_ARCHIVE_ENTRY, prepared.bytes())];
    for file in &closure {
        if file.path() == "skills/sample/SKILL.md" {
            tampered_entries.push((file.path(), b"tampered content"));
        } else {
            tampered_entries.push((file.path(), file.bytes()));
        }
    }
    tampered_entries.sort_by_key(|(path, _)| *path);
    let tampered = copy_archive(&tampered_entries);
    assert!(matches!(
        read_public_package(&tampered),
        Err(BundleError::PreparedContentDigestMismatch { .. })
    ));

    // 4. Undeclared extra file alongside `.hya-prepared.json` fails closed.
    let mut extra_entries = entries.clone();
    extra_entries.push(("extra.txt", b"surprise"));
    extra_entries.sort_by_key(|(path, _)| *path);
    let extra = copy_archive(&extra_entries);
    assert!(matches!(
        read_public_package(&extra),
        Err(BundleError::UnsafePackage)
    ));
}

#[test]
fn prepared_archive_rejects_divergent_agent_prompts_without_source_hook() {
    assert!(!has_source_preparer());

    let benign = BundleSource::new(
        "agent-prompts",
        vec![
            SourceFile::new(
                "bundle.yaml",
                br#"kind: Bundle
schema_version: 2
identity:
  id: acme/prompt-check
  version: 1.0.0
  publisher: acme
agents:
  - id: plain-agent
    role: main
    prompt: prompts/plain.md
  - path: agents/md-agent.md
"#,
            ),
            SourceFile::new("prompts/plain.md", b"Benign plain prompt.\n".as_slice()),
            SourceFile::new(
                "agents/md-agent.md",
                b"---\nid: md-agent\nrole: subagent\n---\nBenign markdown prompt.\n".as_slice(),
            ),
        ],
    );
    let (prepared, closure) = package_closure_with_prepared(&benign).expect("prepare benign");

    // Baseline valid archive decodes cleanly without source hook.
    let mut valid_entries: Vec<(&str, &[u8])> = vec![(PREPARED_ARCHIVE_ENTRY, prepared.bytes())];
    valid_entries.extend(closure.iter().map(|f| (f.path(), f.bytes())));
    valid_entries.sort_by_key(|(path, _)| *path);
    let valid_archive = copy_archive(&valid_entries);
    read_public_package(&valid_archive).expect("valid agent-prompt archive decodes");

    // Tamper plain prompt file bytes while keeping forged `.hya-prepared.json`.
    let mut plain_tampered: Vec<(&str, &[u8])> = vec![(PREPARED_ARCHIVE_ENTRY, prepared.bytes())];
    for file in &closure {
        if file.path() == "prompts/plain.md" {
            plain_tampered.push((file.path(), b"Different prompt on disk.\n"));
        } else {
            plain_tampered.push((file.path(), file.bytes()));
        }
    }
    plain_tampered.sort_by_key(|(path, _)| *path);
    assert!(matches!(
        read_public_package(&copy_archive(&plain_tampered)),
        Err(BundleError::PreparedContentDigestMismatch { ref source_path, .. })
            if source_path == "prompts/plain.md"
    ));

    // Tamper standalone markdown agent body while keeping forged `.hya-prepared.json`.
    let mut md_tampered: Vec<(&str, &[u8])> = vec![(PREPARED_ARCHIVE_ENTRY, prepared.bytes())];
    for file in &closure {
        if file.path() == "agents/md-agent.md" {
            md_tampered.push((
                file.path(),
                b"---\nid: md-agent\nrole: subagent\n---\nDifferent markdown body.\n",
            ));
        } else {
            md_tampered.push((file.path(), file.bytes()));
        }
    }
    md_tampered.sort_by_key(|(path, _)| *path);
    assert!(matches!(
        read_public_package(&copy_archive(&md_tampered)),
        Err(BundleError::PreparedContentDigestMismatch { ref source_path, .. })
            if source_path == "agents/md-agent.md"
    ));
}

#[test]
fn load_first_party_package_enforces_size_limit_before_reading_into_memory() {
    assert!(!has_source_preparer());
    let dir = std::env::temp_dir().join(format!("hya-bundle-oversize-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let oversize = dir.join("hya-core-skills.hyabundle");
    let file = std::fs::File::create(&oversize).expect("create sparse file");
    file.set_len((PUBLIC_PACKAGE_MAX_BYTES as u64) + 1)
        .expect("set sparse length");
    drop(file);

    let result = load_first_party(
        &FirstPartySource::Package(oversize.clone()),
        "hya/core-skills",
    );
    let _ = std::fs::remove_dir_all(&dir);

    assert!(matches!(
        result,
        Err(BundleError::PackageLimitExceeded { limit }) if limit == "archive bytes"
    ));
}
