//! The Bridge version this project was last verified against. Bridge changes behaviour between releases (the
//! connection modes, folder handling, what a deleted folder does to a connection), so a newer one is worth a note.

pub const TESTED_BRIDGE_VERSION: [u64; 3] = [3, 27, 1];

pub fn parse_bridge_version(value: Option<&str>) -> Option<[u64; 3]> {
    let parts = regex!(r"([0-9]+)\.([0-9]+)(?:\.([0-9]+))?").captures(value?)?;
    let number = |index: usize| {
        parts
            .get(index)
            .map_or(0, |m| m.as_str().parse::<u64>().unwrap_or(u64::MAX))
    };
    Some([number(1), number(2), number(3)])
}

/// A note for the user when Bridge is newer (in major or minor) than the version verified here; `None` otherwise.
pub fn bridge_version_note(version: Option<&str>, greeting: Option<&str>) -> Option<String> {
    let parsed = parse_bridge_version(version).or_else(|| parse_bridge_version(greeting))?;
    let [major, minor, _] = parsed;
    let [tested_major, tested_minor, _] = TESTED_BRIDGE_VERSION;
    let join = |v: [u64; 3]| v.map(|n| n.to_string()).join(".");
    (major > tested_major || (major == tested_major && minor > tested_minor)).then(|| {
        format!(
            "Bridge {} is newer than {}, the version this release was verified against. It will most likely work; if something behaves oddly, run `report` and attach it to an issue.",
            join(parsed),
            join(TESTED_BRIDGE_VERSION)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_read_and_only_a_newer_major_or_minor_gets_a_note() {
        assert_eq!(parse_bridge_version(Some("03.27.01")), Some([3, 27, 1]));
        assert_eq!(
            parse_bridge_version(Some("Proton Mail Bridge 03.28.00 ready")),
            Some([3, 28, 0])
        );
        assert_eq!(parse_bridge_version(Some("nothing")), None);
        assert_eq!(bridge_version_note(Some("03.27.01"), None), None);
        assert_eq!(
            bridge_version_note(Some("03.27.09"), None),
            None,
            "a patch release is not news"
        );
        assert!(
            bridge_version_note(Some("03.28.00"), None)
                .unwrap()
                .contains("newer than 3.27.1")
        );
        assert!(
            bridge_version_note(None, Some("Proton Mail Bridge 04.00.00"))
                .unwrap()
                .contains("newer")
        );
        assert_eq!(bridge_version_note(None, None), None);
    }
}
