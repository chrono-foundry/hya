//! Check the proposed contract before updating the descriptor lock.

use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use prost::Message;
use prost_types::{DescriptorProto, EnumDescriptorProto, FileDescriptorSet};

use super::{Service, interfaces};

pub(super) fn check(
    old: &[u8],
    new: &[u8],
    proposed: &BTreeMap<u32, (String, Service)>,
) -> Result<()> {
    for (id, (package, before)) in interfaces(old)? {
        let label = format!("{package}.{}", before.name);
        let (new_package, after) = proposed
            .get(&id)
            .context(format!("removed interface {label} (ID {id})"))?;
        ensure!(
            package == *new_package && before.name == after.name,
            "reassigned interface ID {id} ({label})"
        );
        let old_revision = before
            .options
            .as_ref()
            .context("missing locked interface assignment")?
            .revision();
        let new_revision = after
            .options
            .as_ref()
            .context("missing proposed interface assignment")?
            .revision();
        ensure!(new_revision >= old_revision, "{label} revision decreased");
        for previous in &before.methods {
            let assignment = previous
                .options
                .as_ref()
                .context("missing locked method assignment")?;
            let current = after.methods.iter().find(|method| {
                method
                    .options
                    .as_ref()
                    .is_some_and(|option| option.id == assignment.id)
            });
            ensure!(
                current == Some(previous),
                "changed or removed {label}.{} (method ID {})",
                previous.name,
                assignment.id
            );
        }
        let old_max = before
            .methods
            .last()
            .and_then(|method| method.options.as_ref())
            .map_or(0, |option| option.id);
        for added in after
            .methods
            .iter()
            .filter(|method| !before.methods.iter().any(|old| old.name == method.name))
        {
            let option = added
                .options
                .as_ref()
                .context("missing new method assignment")?;
            ensure!(
                option.id > old_max,
                "{label}.{} must append its method ID",
                added.name
            );
            ensure!(
                option.revision() > old_revision,
                "{label}.{} must be introduced in a new revision",
                added.name
            );
        }
    }
    let old = FileDescriptorSet::decode(old)?;
    let new = FileDescriptorSet::decode(new)?;
    for before in old
        .file
        .iter()
        .filter(|file| file.package().starts_with("hya.native.v3"))
    {
        let after = new
            .file
            .iter()
            .find(|file| file.name() == before.name())
            .context(format!("removed native schema {}", before.name()))?;
        ensure!(
            before.package == after.package
                && before.syntax == after.syntax
                && before.extension == after.extension,
            "changed package, syntax or option assignments in {}",
            before.name()
        );
        messages(&before.message_type, &after.message_type, before.package())?;
        enums(&before.enum_type, &after.enum_type, before.package())?;
    }
    Ok(())
}

fn messages(old: &[DescriptorProto], new: &[DescriptorProto], scope: &str) -> Result<()> {
    for before in old {
        let name = format!("{scope}.{}", before.name());
        let after = new
            .iter()
            .find(|message| before.name == message.name)
            .context(format!("removed message {name}"))?;
        ensure!(
            before.options == after.options
                && before.extension == after.extension
                && after.oneof_decl.starts_with(&before.oneof_decl)
                && before
                    .reserved_range
                    .iter()
                    .all(|range| after.reserved_range.contains(range))
                && before
                    .reserved_name
                    .iter()
                    .all(|field| after.reserved_name.contains(field)),
            "changed message layout for {name}"
        );
        for field in &before.field {
            ensure!(
                after
                    .field
                    .iter()
                    .find(|entry| entry.number == field.number)
                    == Some(field),
                "changed or removed field {name}.{} (tag {})",
                field.name(),
                field.number()
            );
        }
        let old_max = before
            .field
            .iter()
            .map(|field| field.number())
            .max()
            .unwrap_or(0);
        for field in after.field.iter().filter(|field| field.number() <= old_max) {
            ensure!(
                before.field.contains(field),
                "{name}.{} must append its field tag",
                field.name()
            );
        }
        messages(&before.nested_type, &after.nested_type, &name)?;
        enums(&before.enum_type, &after.enum_type, &name)?;
    }
    Ok(())
}

fn enums(old: &[EnumDescriptorProto], new: &[EnumDescriptorProto], scope: &str) -> Result<()> {
    for before in old {
        let name = format!("{scope}.{}", before.name());
        let after = new
            .iter()
            .find(|item| before.name == item.name)
            .context(format!("removed enum {name}"))?;
        // Old protojson readers reject unknown enum names on known fields.
        ensure!(
            before.value == after.value,
            "changed enum values for {name}"
        );
        ensure!(
            before.options == after.options
                && before
                    .reserved_range
                    .iter()
                    .all(|range| after.reserved_range.contains(range))
                && before
                    .reserved_name
                    .iter()
                    .all(|entry| after.reserved_name.contains(entry)),
            "changed enum assignments for {name}"
        );
    }
    Ok(())
}
