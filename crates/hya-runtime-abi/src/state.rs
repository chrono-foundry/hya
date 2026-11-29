//! In-place edits of a [`crate::ProjectionReducer`]'s JSON state.
//!
//! The host folds every event of a log through `apply`, inside each commit.
//! A fold that decodes and re-encodes its whole state costs what the state
//! weighs, so a growing team pays that on every event. [`StateEdit`] decodes
//! and re-encodes only the entries an event touches, keeping the JSON a
//! typed encoding of the state would produce: map keys sorted (as a
//! `BTreeMap` serializes them), top-level fields in declaration order, and
//! empty fields omitted.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::HostError;

/// A reducer state object whose fields are maps keyed by string, arrays,
/// or single values, edited entry by entry.
pub struct StateEdit<'a> {
    fields: &'a mut Map<String, Value>,
}

fn decode<T: DeserializeOwned>(value: &Value) -> Result<T, HostError> {
    T::deserialize(value).map_err(|error| HostError::Internal(format!("reducer state: {error}")))
}

fn encode<T: Serialize>(value: &T) -> Result<Value, HostError> {
    serde_json::to_value(value)
        .map_err(|error| HostError::Internal(format!("reducer state: {error}")))
}

impl<'a> StateEdit<'a> {
    /// Edit `state`; a null state starts empty.
    ///
    /// # Errors
    /// [`HostError::Internal`] when `state` is neither null nor an object.
    pub fn new(state: &'a mut Value) -> Result<Self, HostError> {
        if state.is_null() {
            *state = Value::Object(Map::new());
        }
        match state {
            Value::Object(fields) => Ok(Self { fields }),
            other => Err(HostError::Internal(format!(
                "reducer state is not an object: {other}"
            ))),
        }
    }

    fn map(&self, field: &str) -> Option<&Map<String, Value>> {
        self.fields.get(field).and_then(Value::as_object)
    }

    fn map_mut(&mut self, field: &str) -> &mut Map<String, Value> {
        let value = self
            .fields
            .entry(field)
            .or_insert_with(|| Value::Object(Map::new()));
        if !value.is_object() {
            *value = Value::Object(Map::new());
        }
        match value {
            Value::Object(map) => map,
            _ => unreachable!("the field was just made an object"),
        }
    }

    fn array_mut(&mut self, field: &str) -> &mut Vec<Value> {
        let value = self
            .fields
            .entry(field)
            .or_insert_with(|| Value::Array(Vec::new()));
        if !value.is_array() {
            *value = Value::Array(Vec::new());
        }
        match value {
            Value::Array(items) => items,
            _ => unreachable!("the field was just made an array"),
        }
    }

    /// Entry `key` of the map `field`, decoded.
    ///
    /// # Errors
    /// [`HostError::Internal`] when the entry does not decode as `T`.
    pub fn get<T: DeserializeOwned>(&self, field: &str, key: &str) -> Result<Option<T>, HostError> {
        self.raw(field, key).map(decode).transpose()
    }

    /// Entry `key` of the map `field`, as stored.
    #[must_use]
    pub fn raw(&self, field: &str, key: &str) -> Option<&Value> {
        self.map(field).and_then(|map| map.get(key))
    }

    /// Mutable entry `key` of the map `field`, as stored.
    pub fn raw_mut(&mut self, field: &str, key: &str) -> Option<&mut Value> {
        self.fields
            .get_mut(field)
            .and_then(Value::as_object_mut)
            .and_then(|map| map.get_mut(key))
    }

    /// Whether the map `field` has `key`.
    #[must_use]
    pub fn contains(&self, field: &str, key: &str) -> bool {
        self.raw(field, key).is_some()
    }

    /// Keys of the map `field`, in order.
    #[must_use]
    pub fn keys(&self, field: &str) -> Vec<String> {
        self.map(field)
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Set entry `key` of the map `field` to `value`, keeping keys sorted.
    ///
    /// # Errors
    /// [`HostError::Internal`] when `value` does not encode.
    pub fn put<T: Serialize>(
        &mut self,
        field: &str,
        key: &str,
        value: &T,
    ) -> Result<(), HostError> {
        let value = encode(value)?;
        self.put_raw(field, key, value);
        Ok(())
    }

    /// Set entry `key` of the map `field` to an encoded `value`, keeping
    /// keys sorted.
    pub fn put_raw(&mut self, field: &str, key: &str, value: Value) {
        let map = self.map_mut(field);
        if let Some(slot) = map.get_mut(key) {
            *slot = value;
            return;
        }
        let index = map.keys().take_while(|known| known.as_str() < key).count();
        map.shift_insert(index, key.to_owned(), value);
    }

    /// Remove entry `key` of the map `field`, returning it decoded.
    ///
    /// # Errors
    /// [`HostError::Internal`] when the removed entry does not decode as `T`.
    pub fn remove<T: DeserializeOwned>(
        &mut self,
        field: &str,
        key: &str,
    ) -> Result<Option<T>, HostError> {
        self.fields
            .get_mut(field)
            .and_then(Value::as_object_mut)
            .and_then(|map| map.shift_remove(key))
            .map(|value| decode(&value))
            .transpose()
    }

    /// Length of the array `field`.
    #[must_use]
    pub fn len(&self, field: &str) -> usize {
        self.fields
            .get(field)
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    }

    /// Items of the array `field`, as stored.
    #[must_use]
    pub fn items(&self, field: &str) -> &[Value] {
        self.fields
            .get(field)
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    }

    /// Item `index` of the array `field`, decoded.
    ///
    /// # Errors
    /// [`HostError::Internal`] when the item does not decode as `T`.
    pub fn item<T: DeserializeOwned>(
        &self,
        field: &str,
        index: usize,
    ) -> Result<Option<T>, HostError> {
        self.items(field).get(index).map(decode).transpose()
    }

    /// Set item `index` of the array `field`, or append it at its end.
    ///
    /// # Errors
    /// [`HostError::Internal`] when `value` does not encode.
    pub fn set_item<T: Serialize>(
        &mut self,
        field: &str,
        index: usize,
        value: &T,
    ) -> Result<(), HostError> {
        let value = encode(value)?;
        let items = self.array_mut(field);
        match items.get_mut(index) {
            Some(slot) => *slot = value,
            None => items.push(value),
        }
        Ok(())
    }

    /// Append `value` to the array `field`; returns its index.
    ///
    /// # Errors
    /// [`HostError::Internal`] when `value` does not encode.
    pub fn push<T: Serialize>(&mut self, field: &str, value: &T) -> Result<usize, HostError> {
        let value = encode(value)?;
        let items = self.array_mut(field);
        items.push(value);
        Ok(items.len() - 1)
    }

    /// The single-value field `field`, decoded.
    ///
    /// # Errors
    /// [`HostError::Internal`] when the field does not decode as `T`.
    pub fn field<T: DeserializeOwned>(&self, field: &str) -> Result<Option<T>, HostError> {
        self.fields.get(field).map(decode).transpose()
    }

    /// Set the single-value field `field`.
    ///
    /// # Errors
    /// [`HostError::Internal`] when `value` does not encode.
    pub fn set_field<T: Serialize>(&mut self, field: &str, value: &T) -> Result<(), HostError> {
        let value = encode(value)?;
        self.fields.insert(field.to_owned(), value);
        Ok(())
    }

    /// Drop empty fields (null, `[]`, `{}`) and order the rest as `order`
    /// lists them, as the typed encoding of the state would.
    pub fn finish(self, order: &[&str]) {
        self.fields.retain(|_, value| match value {
            Value::Null => false,
            Value::Array(items) => !items.is_empty(),
            Value::Object(map) => !map.is_empty(),
            _ => true,
        });
        let rank = |key: &str| order.iter().position(|known| *known == key);
        let ordered = self
            .fields
            .keys()
            .map(|key| rank(key))
            .collect::<Vec<_>>()
            .windows(2)
            .all(|pair| pair[0] < pair[1]);
        if !ordered {
            let mut fields = std::mem::take(self.fields);
            for key in order {
                if let Some(value) = fields.shift_remove(*key) {
                    self.fields.insert((*key).to_owned(), value);
                }
            }
            self.fields.append(&mut fields);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::collections::BTreeMap;

    use serde::{Deserialize, Serialize};
    use serde_json::json;

    use super::*;

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    struct State {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        log: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        latest: Option<u64>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        counts: BTreeMap<String, u64>,
    }

    const ORDER: &[&str] = &["log", "latest", "counts"];

    /// Edits reproduce the typed encoding: sorted map keys, declared field
    /// order, and no empty fields.
    #[test]
    fn edits_keep_the_typed_encoding() {
        let mut typed = State::default();
        let mut state = Value::Null;
        let steps: Vec<(&str, u64)> = vec![("b", 2), ("a", 1), ("c", 3), ("a", 4)];
        for (key, value) in steps {
            typed.counts.insert(key.into(), value);
            typed.latest = Some(value);
            let mut edit = StateEdit::new(&mut state).unwrap();
            edit.put("counts", key, &value).unwrap();
            edit.set_field("latest", &value).unwrap();
            edit.finish(ORDER);
            assert_eq!(
                serde_json::to_string(&state).unwrap(),
                serde_json::to_string(&typed).unwrap()
            );
        }
        typed.log.push("x".into());
        typed.counts.remove("b");
        let mut edit = StateEdit::new(&mut state).unwrap();
        assert_eq!(edit.push("log", &"x").unwrap(), 0);
        assert_eq!(edit.remove::<u64>("counts", "b").unwrap(), Some(2));
        edit.finish(ORDER);
        assert_eq!(
            serde_json::to_string(&state).unwrap(),
            serde_json::to_string(&typed).unwrap()
        );
        for key in ["a", "c"] {
            StateEdit::new(&mut state)
                .unwrap()
                .remove::<u64>("counts", key)
                .unwrap();
        }
        StateEdit::new(&mut state).unwrap().finish(ORDER);
        assert_eq!(state, json!({"log": ["x"], "latest": 4}));
    }
}
