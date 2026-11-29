//! Test copies of the public package encoding: the tooling writer's COPY
//! codec without header encryption, over hand-picked or closure entries.

#![allow(clippy::expect_used)]

use std::io::Cursor;

use hya_bundle::{BundleSource, package_closure};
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

/// The public package of `source`: its [`package_closure`] in the COPY encoding.
pub fn closure_archive(source: &BundleSource) -> Vec<u8> {
    let closure = package_closure(source).expect("package closure");
    let entries: Vec<(&str, &[u8])> = closure
        .iter()
        .map(|file| (file.path(), file.bytes()))
        .collect();
    public_copy_archive(&entries)
}
