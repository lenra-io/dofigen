use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use std::collections::HashMap;

/// Serialize a map with its entries sorted by key.
///
/// Using the sorted entries instead of the map iteration order keeps the
/// generated YAML independent from the randomized `HashMap` hasher.
pub(crate) fn sorted_map<K, V, S>(map: &HashMap<K, V>, serializer: S) -> Result<S::Ok, S::Error>
where
    K: Ord + Serialize,
    V: Serialize,
    S: Serializer,
{
    let mut entries = map.iter().collect::<Vec<_>>();
    entries.sort_by(|(left, _), (right, _)| left.cmp(right));

    let mut serializer = serializer.serialize_map(Some(entries.len()))?;
    for (key, value) in entries {
        serializer.serialize_entry(key, value)?;
    }
    serializer.end()
}
