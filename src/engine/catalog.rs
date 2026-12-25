use crate::engine::EngineKind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CatalogEntry {
    pub(crate) id: &'static str,
    pub(crate) kind: EngineKind,
    pub(crate) version: &'static str,
    pub(crate) url: &'static str,
    pub(crate) expected_size: u64,
    pub(crate) sha256: &'static str,
    pub(crate) description: &'static str,
}

const VERIFIED_CATALOG: &[CatalogEntry] = &[
    CatalogEntry {
        id: "sikarugir-10.0_8",
        kind: EngineKind::Wine,
        version: "10.0_8",
        url: "https://github.com/Sikarugir-App/Engines/releases/download/v1.0/WS12WineSikarugir10.0_8.tar.xz",
        expected_size: 166_321_980,
        sha256: "2a6bcf2a3bf13cddf825599b6bc1e3659cbf71e1282c6d77141a92f6ac8d4c68",
        description: "Wine Sikarugir 10.0 (rev 8) — msync, esync, WoW64, DXMT Metal view support",
    },
    CatalogEntry {
        id: "wine-staging-11.23",
        kind: EngineKind::Wine,
        version: "11.23",
        url: "https://github.com/Gcenx/macOS_Wine_builds/releases/download/11.23/wine-staging-11.23-macos-x64.tar.xz",
        expected_size: 228_346_412,
        sha256: "a0ed1eb91bdb90e255c62c4ad60521ac4b7b88bbb8759775c61d8921ef5eed63",
        description: "Upstream Wine Staging 11.23 macOS x64 — builtin wined3d only (no DXMT Metal view)",
    },
    CatalogEntry {
        id: "v0.81",
        kind: EngineKind::Dxmt,
        version: "v0.81",
        url: "https://github.com/3Shain/dxmt/releases/download/v0.81/dxmt-v0.81.tar.gz",
        expected_size: 35_092_578,
        sha256: "476e59eccd974c3dc74510ea8a9d8d923684414ff1a67c3c76d919cc05eccbe3",
        description: "DXMT v0.81 — Direct3D 10/11 to Metal translation layer (64-bit & 32-bit WoW64)",
    },
];

pub(super) fn find_catalog_entry(kind: EngineKind, id: &str) -> Option<&'static CatalogEntry> {
    VERIFIED_CATALOG
        .iter()
        .find(|entry| entry.kind == kind && entry.id == id)
}

pub(crate) fn list_catalog(kind: Option<EngineKind>) -> Vec<&'static CatalogEntry> {
    VERIFIED_CATALOG
        .iter()
        .filter(|entry| kind.is_none_or(|k| entry.kind == k))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_lookup_and_filtering_work() {
        let sika = find_catalog_entry(EngineKind::Wine, "sikarugir-10.0_8").expect("sikarugir");
        assert_eq!(sika.expected_size, 166_321_980);
        assert!(find_catalog_entry(EngineKind::Dxmt, "sikarugir-10.0_8").is_none());

        let dxmt = find_catalog_entry(EngineKind::Dxmt, "v0.81").expect("dxmt");
        assert_eq!(dxmt.expected_size, 35_092_578);

        assert_eq!(list_catalog(None).len(), 3);
        assert_eq!(list_catalog(Some(EngineKind::Wine)).len(), 2);
        assert_eq!(list_catalog(Some(EngineKind::Dxmt)).len(), 1);
    }

    #[test]
    fn catalog_entries_satisfy_invariants() {
        let mut seen = std::collections::HashSet::new();
        for entry in VERIFIED_CATALOG {
            assert!(crate::recipe::validate_id(entry.id), "invalid id: {}", entry.id);
            assert!(seen.insert((entry.kind.as_str(), entry.id)), "duplicate entry: {}", entry.id);
            assert!(entry.url.starts_with("https://"), "url must be https: {}", entry.url);
            assert!(entry.expected_size > 0);
            assert_eq!(entry.sha256.len(), 64);
            assert!(
                entry
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "sha256 must be lowercase hex: {}",
                entry.sha256
            );
        }
    }
}
