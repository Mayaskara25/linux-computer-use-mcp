//! The agent skill shipped inside the binary, so its advice always matches the installed tools.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

pub const SKILL_NAME: &str = "linux-desktop";
pub const SKILL_MD: &str = include_str!("../skills/linux-desktop/SKILL.md");

/// Skill folders of the agents set up under `home`; `~/.agents/skills` when there are none yet.
pub fn default_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [".claude", ".agents"]
        .iter()
        .filter(|d| home.join(d).is_dir())
        .map(|d| home.join(d).join("skills"))
        .collect();
    if dirs.is_empty() {
        dirs.push(home.join(".agents/skills"));
    }
    dirs
}

/// Write the skill to `<skills_dir>/linux-desktop/SKILL.md`. A different existing file is kept
/// next to it as `SKILL.md.bak`. Returns one line saying what happened.
pub fn install(skills_dir: &Path) -> Result<String> {
    let dir = skills_dir.join(SKILL_NAME);
    let path = dir.join("SKILL.md");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut changed = false;
    for (name, text) in [
        (
            "desktop.md",
            include_str!("../skills/linux-desktop/references/desktop.md"),
        ),
        (
            "background.md",
            include_str!("../skills/linux-desktop/references/background.md"),
        ),
    ] {
        let refs = dir.join("references");
        std::fs::create_dir_all(&refs)?;
        let file = refs.join(name);
        if file.exists() {
            let old = std::fs::read(&file)?;
            if old == text.as_bytes() {
                continue;
            }
            std::fs::write(refs.join(format!("{name}.bak")), old)?;
        }
        std::fs::write(file, text)?;
        changed = true;
    }
    let verb = match std::fs::read(&path) {
        Ok(old) if old == SKILL_MD.as_bytes() => {
            let status = if changed {
                "updated references"
            } else {
                "already up to date"
            };
            return Ok(format!("{status}: {}", path.display()));
        }
        Ok(old) => {
            let bak = dir.join("SKILL.md.bak");
            std::fs::write(&bak, old).with_context(|| format!("writing {}", bak.display()))?;
            "updated (old version in SKILL.md.bak)"
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "installed",
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    std::fs::write(&path, SKILL_MD).with_context(|| format!("writing {}", path.display()))?;
    Ok(format!("{verb}: {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_names_the_skill() {
        let mut lines = SKILL_MD.lines();
        assert_eq!(lines.next(), Some("---"));
        assert_eq!(lines.next(), Some("name: linux-desktop"));
        let description = lines.next().unwrap();
        assert!(description.starts_with("description: "));
        assert!(description.len() <= 1024);
        assert_eq!(lines.next(), Some("---"));
    }

    /// Every tool the skill names must exist.
    #[test]
    fn mentioned_tools_exist() {
        let launch = crate::mcp::tools::launch_tool_definition();
        let mut tools: Vec<&str> = crate::mcp::tools::tool_definitions()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        let terminal = crate::mcp::terminal::tool_definition();
        tools.extend(launch["name"].as_str());
        let tab = crate::mcp::tools::tab_tool_definition();
        tools.extend(tab["name"].as_str());
        tools.extend(terminal["name"].as_str());
        for word in SKILL_MD.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            if word.len() > "desktop_".len() && word.starts_with("desktop_") {
                assert!(tools.contains(&word), "unknown tool {word}");
            }
        }
    }

    #[test]
    fn install_creates_updates_and_backs_up() {
        let home = std::env::temp_dir().join(format!("ldm-skill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let dirs = default_dirs(&home);
        assert_eq!(dirs, vec![home.join(".claude/skills")]);
        assert!(install(&dirs[0]).unwrap().starts_with("installed"));
        assert!(install(&dirs[0]).unwrap().starts_with("already"));
        assert!(
            dirs[0]
                .join("linux-desktop/references/desktop.md")
                .is_file()
        );
        let file = dirs[0].join("linux-desktop/SKILL.md");
        std::fs::write(&file, "mine").unwrap();
        assert!(install(&dirs[0]).unwrap().starts_with("updated"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), SKILL_MD);
        let bak = dirs[0].join("linux-desktop/SKILL.md.bak");
        assert_eq!(std::fs::read_to_string(bak).unwrap(), "mine");
        std::fs::remove_dir_all(&home).unwrap();
        assert_eq!(default_dirs(&home), vec![home.join(".agents/skills")]);
    }
}
