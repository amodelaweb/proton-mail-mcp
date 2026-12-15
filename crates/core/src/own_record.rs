//! A stored record looked up by an id that comes from a caller. In JS, "constructor" or "__proto__" named inherited
//! things on a plain object; a Rust map only holds its own keys, so a plain lookup is already safe. This keeps the
//! reference's name for JSON stores read as `serde_json::Map`.

use serde_json::{Map, Value};

pub fn own_record<'a>(map: &'a Map<String, Value>, id: &str) -> Option<&'a Value> {
    map.get(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_record_sees_own_keys_only() {
        let map = serde_json::json!({"a": {"id": "a"}});
        let map = map.as_object().unwrap();
        assert_eq!(own_record(map, "a"), Some(&serde_json::json!({"id": "a"})));
        for key in [
            "constructor",
            "__proto__",
            "toString",
            "hasOwnProperty",
            "valueOf",
        ] {
            assert_eq!(own_record(map, key), None, "{key}");
        }
    }
}
