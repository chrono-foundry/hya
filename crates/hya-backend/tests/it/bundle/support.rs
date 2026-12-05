//! Test copies of the public package encoding: the tooling writer's COPY
//! codec without header encryption, over hand-picked or closure entries.

#![allow(clippy::expect_used)]

use std::io::Cursor;

use hya_backend::bundle::prepare::package_closure_with_prepared;
use hya_backend::bundle::{BundleSource, PREPARED_ARCHIVE_ENTRY};
use sevenz_rust2::{ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod};

pub fn build_archive(methods: Vec<EncoderConfiguration>, entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).expect("writer");
    writer.set_encrypt_header(false);
    writer.set_content_methods(methods);
    for (name, bytes) in entries {
        writer
            .push_archive_entry(ArchiveEntry::new_file(name), Some(Cursor::new(*bytes)))
            .expect("push entry");
    }
    writer.finish().expect("finish").into_inner()
}

pub fn public_copy_archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
    build_archive(
        vec![EncoderConfiguration::new(EncoderMethod::COPY)],
        entries,
    )
}

/// The public package of `source`: its pre-prepared catalog entry plus declared
/// closure in deterministic sorted order with the COPY encoding.
pub fn closure_archive(source: &BundleSource) -> Vec<u8> {
    let (prepared, closure) = package_closure_with_prepared(source).expect("package closure");
    let mut entries: Vec<(&str, &[u8])> = Vec::with_capacity(closure.len() + 1);
    entries.push((PREPARED_ARCHIVE_ENTRY, prepared.bytes()));
    entries.extend(closure.iter().map(|file| (file.path(), file.bytes())));
    entries.sort_by_key(|(path, _)| *path);
    public_copy_archive(&entries)
}
