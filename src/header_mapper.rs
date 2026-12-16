use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::header_detect::{
    FolderScanResult, OptionalRoleSource, SheetImportPlan, DEFAULT_PREVIEW_ROWS,
};
use crate::schema::{map_header, normalize_header_token, CanonicalCol};

/// Optional reusable JSON mapping profile saved under `./mapping_profiles/*.json`.
///
/// Used ONLY for optional GL analysis role tagging (`optional_gl_role`) and derived
/// GL views; raw worksheet columns are always imported losslessly regardless of mappings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MappingProfile {
    pub profile_name: String,
    #[serde(default = "default_scan_rows")]
    pub header_scan_rows: usize,
    #[serde(default)]
    pub mappings: HashMap<CanonicalCol, Vec<String>>,
    #[serde(default)]
    pub explicit_overrides: HashMap<String, CanonicalCol>,
    #[serde(default)]
    pub ignored_headers: Vec<String>,
}

fn default_scan_rows() -> usize {
    DEFAULT_PREVIEW_ROWS
}

impl MappingProfile {
    pub fn resolve_header(&self, raw_header: &str) -> Option<Option<CanonicalCol>> {
        let norm = normalize_header_token(raw_header);
        if norm.is_empty() {
            return None;
        }
        if self
            .ignored_headers
            .iter()
            .any(|h| normalize_header_token(h) == norm)
        {
            return Some(None);
        }
        if let Some(&target) = self.explicit_overrides.get(&norm) {
            return Some(Some(target));
        }
        for (raw_k, &target) in &self.explicit_overrides {
            if normalize_header_token(raw_k) == norm {
                return Some(Some(target));
            }
        }
        for (&canonical, aliases) in &self.mappings {
            if aliases.iter().any(|a| normalize_header_token(a) == norm) {
                return Some(Some(canonical));
            }
        }
        None
    }
}

pub fn default_profiles_dir() -> PathBuf {
    PathBuf::from("./mapping_profiles")
}

/// Loads all valid `*.json` optional GL role profiles from `dir`.
pub fn load_profiles(dir: &Path) -> Vec<MappingProfile> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut profiles = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_json = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        if !is_json || !path.is_file() {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(profile) = serde_json::from_str::<MappingProfile>(&raw) {
                profiles.push(profile);
            }
        }
    }
    profiles.sort_by(|a, b| a.profile_name.cmp(&b.profile_name));
    profiles
}

/// Saves a `MappingProfile` as sanitized JSON under `dir/<profile>.json`.
pub fn save_profile(dir: &Path, profile: &MappingProfile) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating profiles directory {}", dir.display()))?;
    let slug: String = profile
        .profile_name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let file_stem = if slug.trim_matches('_').is_empty() {
        "custom_profile"
    } else {
        slug.trim_matches('_')
    };
    let path = dir.join(format!("{file_stem}.json"));
    let json = serde_json::to_string_pretty(profile).context("serializing mapping profile")?;
    std::fs::write(&path, json).with_context(|| format!("writing profile {}", path.display()))?;
    Ok(path)
}

/// Picks the best-matching saved profile for optional GL roles (requires >= 2 profile hits).
pub fn auto_match_profile<'a>(
    profiles: &'a [MappingProfile],
    scan: &FolderScanResult,
) -> Option<&'a MappingProfile> {
    let mut best: Option<(usize, &'a MappingProfile)> = None;
    for prof in profiles {
        let mut hits = 0usize;
        for sheet in &scan.sheets {
            for col in &sheet.columns {
                if let Some(hdr) = &col.original_header {
                    if matches!(prof.resolve_header(hdr), Some(Some(_))) {
                        hits += 1;
                    }
                }
            }
        }
        if hits >= 2 {
            match best {
                Some((best_hits, _)) if hits <= best_hits => {}
                _ => best = Some((hits, prof)),
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Applies an optional `MappingProfile` over scanned sheets' `optional_gl_role` tags.
/// Never drops, reorders, or renames any column.
pub fn apply_profile_to_scan(scan: &mut FolderScanResult, profile: Option<&MappingProfile>) {
    for sheet in &mut scan.sheets {
        let mut used = HashSet::new();
        let mut resolved_by_profile = vec![false; sheet.columns.len()];

        if let Some(prof) = profile {
            for (idx, col) in sheet.columns.iter_mut().enumerate() {
                let Some(raw) = col.original_header.as_deref() else {
                    continue;
                };
                if let Some(override_result) = prof.resolve_header(raw) {
                    resolved_by_profile[idx] = true;
                    match override_result {
                        Some(role) if used.insert(role) => {
                            col.optional_gl_role = Some(role);
                            col.optional_role_source = OptionalRoleSource::Profile;
                        }
                        _ => {
                            col.optional_gl_role = None;
                            col.optional_role_source = OptionalRoleSource::None;
                        }
                    }
                }
            }
        }

        for (idx, col) in sheet.columns.iter_mut().enumerate() {
            if resolved_by_profile[idx] {
                continue;
            }
            match col.original_header.as_deref().and_then(map_header) {
                Some(role) if used.insert(role) => {
                    col.optional_gl_role = Some(role);
                    col.optional_role_source = OptionalRoleSource::AutoSuggested;
                }
                _ => {
                    col.optional_gl_role = None;
                    col.optional_role_source = OptionalRoleSource::None;
                }
            }
        }
    }
}

/// Sets a manual optional GL role on a single sheet column without modifying the raw column.
pub fn set_manual_optional_role(
    sheet: &mut SheetImportPlan,
    col_pos: usize,
    role: Option<CanonicalCol>,
) {
    if let Some(new_role) = role {
        for other in &mut sheet.columns {
            if other.col_pos != col_pos && other.optional_gl_role == Some(new_role) {
                other.optional_gl_role = None;
                other.optional_role_source = OptionalRoleSource::None;
            }
        }
    }
    if let Some(col) = sheet.columns.iter_mut().find(|c| c.col_pos == col_pos) {
        col.optional_gl_role = role;
        col.optional_role_source = OptionalRoleSource::Manual;
    }
}

/// Captures optional GL role choices into a saveable `MappingProfile`.
pub fn build_profile_from_scan(
    profile_name: String,
    header_scan_rows: usize,
    scan: &FolderScanResult,
) -> MappingProfile {
    let mut mappings: HashMap<CanonicalCol, Vec<String>> = HashMap::new();
    let mut explicit_overrides: HashMap<String, CanonicalCol> = HashMap::new();
    let mut ignored_headers: Vec<String> = Vec::new();

    for sheet in &scan.sheets {
        for col in &sheet.columns {
            let Some(raw) = col.original_header.as_deref() else {
                continue;
            };
            let norm = normalize_header_token(raw);
            if norm.is_empty() {
                continue;
            }
            match col.optional_gl_role {
                Some(role) => {
                    let list = mappings.entry(role).or_default();
                    if !list.iter().any(|existing| existing == &norm) {
                        list.push(norm.clone());
                    }
                    if col.optional_role_source == OptionalRoleSource::Manual
                        || col.optional_role_source == OptionalRoleSource::Profile
                    {
                        explicit_overrides.insert(norm, role);
                    }
                }
                None => {
                    if col.optional_role_source == OptionalRoleSource::Manual
                        && !ignored_headers.iter().any(|h| h == &norm)
                    {
                        ignored_headers.push(norm);
                    }
                }
            }
        }
    }

    MappingProfile {
        profile_name,
        header_scan_rows,
        mappings,
        explicit_overrides,
        ignored_headers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_reloads_optional_gl_profile() {
        let base = std::env::temp_dir().join(format!("rustd_prof_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mut prof = MappingProfile {
            profile_name: "Client Alpha".into(),
            header_scan_rows: 50,
            mappings: HashMap::new(),
            explicit_overrides: HashMap::new(),
            ignored_headers: vec!["auth_id".into()],
        };
        prof.explicit_overrides
            .insert("lcy_amount".into(), CanonicalCol::Debit);

        let saved = save_profile(&base, &prof).expect("save profile");
        assert!(saved.exists());
        let loaded = load_profiles(&base);
        assert_eq!(loaded.len(), 1);
        assert_eq!(
            loaded[0].resolve_header("LCY_AMOUNT"),
            Some(Some(CanonicalCol::Debit))
        );
        assert_eq!(loaded[0].resolve_header("AUTH_ID"), Some(None));
        let _ = std::fs::remove_dir_all(&base);
    }
}
