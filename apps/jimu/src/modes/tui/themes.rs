use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
/// Discover custom JSON themes from `~/.jimu/themes/*.json` (user-level) and
/// `<cwd>/.jimu/themes/*.json` (project-level). Project themes override user themes of the same
/// name. Malformed JSON files produce warnings and are skipped without blocking startup.
#[cfg(feature = "tui")]
pub fn discover_custom_themes(
    jimu_home: &Path,
    cwd: &Path,
) -> (
    BTreeMap<String, jimu_tui::engine::theme::ThemeOverrides>,
    Vec<String>,
) {
    let mut themes: BTreeMap<String, jimu_tui::engine::theme::ThemeOverrides> = BTreeMap::new();
    let mut warnings: Vec<String> = Vec::new();

    let user_dir = jimu_home.join("themes");
    let project_dir = cwd.join(".jimu").join("themes");

    let mut dirs = vec![user_dir.clone()];
    if !crate::session::paths_same_dir(&user_dir, &project_dir) {
        dirs.push(project_dir);
    }

    for dir in dirs {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = read_dir
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            })
            .collect();
        files.sort();

        for path in files {
            let Some(stem) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let raw = match fs::read_to_string(&path) {
                Ok(raw) => raw,
                Err(err) => {
                    warnings.push(format!("failed to read theme {}: {err}", path.display()));
                    continue;
                }
            };
            match serde_json::from_str::<jimu_tui::engine::theme::ThemeOverrides>(&raw) {
                Ok(overrides) => {
                    // Replace any existing case-insensitive match so project overrides user cleanly.
                    let lower = stem.to_ascii_lowercase();
                    let prev_key = themes
                        .keys()
                        .find(|k| k.to_ascii_lowercase() == lower)
                        .cloned();
                    if let Some(prev) = prev_key
                        && prev != stem
                    {
                        themes.remove(&prev);
                    }
                    themes.insert(stem.to_owned(), overrides);
                }
                Err(err) => {
                    warnings.push(format!(
                        "theme {} skipped (invalid JSON): {err}",
                        path.display()
                    ));
                }
            }
        }
    }

    (themes, warnings)
}
