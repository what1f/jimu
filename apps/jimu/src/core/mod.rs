pub mod config;
pub mod docs;
pub mod prompt;
pub mod session;
pub mod trust;

#[cfg(not(target_os = "ios"))]
pub use jimu_host::subprocess;
pub use jimu_host::{approval, command_tools, env, hooks, mcp, providers, tools};

/// Select CLI text using the process message locale.
pub fn localized(english: &'static str, chinese: &'static str) -> &'static str {
    if ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|s| !s.is_empty()))
        .is_some_and(|s| {
            s.split(['_', '-', '.'])
                .next()
                .is_some_and(|l| l.eq_ignore_ascii_case("zh"))
        })
    {
        chinese
    } else {
        english
    }
}
