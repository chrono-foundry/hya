//! Check the proposed contract before updating the descriptor lock.

use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use prost::Message;
use prost_types::{
    DescriptorProto, EnumDescriptorProto, FileDescriptorSet, field_descriptor_proto::Label,
};

use super::{Service, interfaces};
use crate::abi_v3::Policy;

pub(crate) fn check(
    old: &[u8],
    new: &[u8],
    proposed: &BTreeMap<u32, (String, Service)>,
    policy: &Policy,
) -> Result<()> {
    for (id, (pkg, before)) in interfaces(old)? {
        let label = format!("{pkg}.{}", before.name);
        let Some((new_pkg, after)) = proposed.get(&id) else {
            ensure!(
                policy.retired_interface(id, &label),
                "removed interface {label} (ID {id})"
            );
            continue;
        };
        ensure!(
            pkg == *new_pkg && before.name == after.name,
            "reassigned interface ID {id} ({label})"
        );
        let old_rev = before
            .options
            .as_ref()
            .context("missing locked interface assignment")?
            .revision();
        let new_rev = after
            .options
            .as_ref()
            .context("missing proposed interface assignment")?
            .revision();
        ensure!(new_rev >= old_rev, "{label} revision decreased");
        for prev in &before.methods {
            let assign = prev
                .options
                .as_ref()
                .context("missing locked method assignment")?;
            let cur = after
                .methods
                .iter()
                .find(|m| m.options.as_ref().is_some_and(|o| o.id == assign.id));
            ensure!(
                cur == Some(prev)
                    || (cur.is_none() && policy.retired_method(id, &label, assign.id, &prev.name)),
                "changed or removed {label}.{} (method ID {})",
                prev.name,
                assign.id
            );
        }
        let old_max = before
            .methods
            .last()
            .and_then(|m| m.options.as_ref())
            .map_or(0, |o| o.id);
        for added in after
            .methods
            .iter()
            .filter(|m| !before.methods.iter().any(|o| o.name == m.name))
        {
            let opt = added
                .options
                .as_ref()
                .context("missing new method assignment")?;
            ensure!(
                opt.id > old_max,
                "{label}.{} must append its method ID",
                added.name
            );
            ensure!(
                opt.revision() > old_rev,
                "{label}.{} must be introduced in a new revision",
                added.name
            );
        }
    }
    let (old, new) = (
        FileDescriptorSet::decode(old)?,
        FileDescriptorSet::decode(new)?,
    );
    for before in old
        .file
        .iter()
        .filter(|f| f.package().starts_with("hya.native.v3"))
    {
        let after = new
            .file
            .iter()
            .find(|f| f.name() == before.name())
            .with_context(|| format!("removed native schema {}", before.name()))?;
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
    let oneof_name = |m: &DescriptorProto, i: Option<i32>| {
        i.and_then(|i| m.oneof_decl.get(i as usize))
            .map(|d| d.name.clone())
    };
    for before in old {
        let name = format!("{scope}.{}", before.name());
        let after = new
            .iter()
            .find(|m| before.name == m.name)
            .with_context(|| format!("removed message {name}"))?;
        ensure!(
            before.options == after.options
                && before.extension == after.extension
                && before
                    .oneof_decl
                    .iter()
                    .all(|o| after.oneof_decl.contains(o))
                && before
                    .reserved_range
                    .iter()
                    .all(|r| after.reserved_range.contains(r))
                && before
                    .reserved_name
                    .iter()
                    .all(|n| after.reserved_name.contains(n)),
            "changed message layout for {name}"
        );
        for f in &before.field {
            let cur = after.field.iter().find(|e| e.number == f.number);
            ensure!(
                cur.is_some_and(|c| {
                    let mut norm = c.clone();
                    norm.oneof_index = f.oneof_index;
                    norm == *f
                        && oneof_name(before, f.oneof_index) == oneof_name(after, c.oneof_index)
                }),
                "changed or removed field {name}.{} (tag {})",
                f.name(),
                f.number()
            );
        }
        ensure!(
            after
                .field
                .iter()
                .filter(|f| !before.field.iter().any(|o| o.number == f.number))
                .all(|f| f.label() != Label::Required),
            "added required field to {name}"
        );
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
            .find(|i| before.name == i.name)
            .with_context(|| format!("removed enum {name}"))?;
        ensure!(
            before.value == after.value,
            "changed enum values for {name}"
        );
        ensure!(
            before.options == after.options
                && before
                    .reserved_range
                    .iter()
                    .all(|r| after.reserved_range.contains(r))
                && before
                    .reserved_name
                    .iter()
                    .all(|n| after.reserved_name.contains(n)),
            "changed enum assignments for {name}"
        );
    }
    Ok(())
}
