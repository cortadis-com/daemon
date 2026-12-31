//! `cortadis setup`: install the Cortadis skills for the coding agents on this machine.
//!
//! The skills are layered: `cortadis` is the core every Cortadis task loads, and it
//! points to `cortadis-rooms`, `-teamwork`, `-mail` and `-scripting`, which load only
//! when the task needs them. They are the Claude Code plugin's skills, compiled in, so
//! a CLI upgrade is also a skills upgrade: `setup` and `doctor` compare what is on disk
//! with these copies. Every tool here reads the same Agent Skills format
//! (`<skills dir>/<name>/SKILL.md`). Nothing is written without a yes, typed or `--yes`.

use crate::{Ctx, ui};
use serde::Serialize;
use serde_json::json;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

/// (name, SKILL.md). The core comes first.
pub const SKILLS: &[(&str, &str)] = &[
    (
        "cortadis",
        include_str!("../skills/skills/cortadis/SKILL.md"),
    ),
    (
        "cortadis-rooms",
        include_str!("../skills/skills/cortadis-rooms/SKILL.md"),
    ),
    (
        "cortadis-teamwork",
        include_str!("../skills/skills/cortadis-teamwork/SKILL.md"),
    ),
    (
        "cortadis-mail",
        include_str!("../skills/skills/cortadis-mail/SKILL.md"),
    ),
    (
        "cortadis-scripting",
        include_str!("../skills/skills/cortadis-scripting/SKILL.md"),
    ),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tool {
    Claude,
    Codex,
    Gemini,
    Cursor,
    Copilot,
    Opencode,
}

/// Where each tool keeps user skills, and how to tell it's installed. One row per
/// tool: a new tool or a moved folder is a change here and nowhere else.
struct Spec {
    name: &'static str,
    /// Its config folder, under the home folder.
    home_dir: &'static str,
    /// Its user skills folder, under the home folder.
    skills_dir: &'static str,
    command: &'static str,
}

impl Tool {
    pub const ALL: [Tool; 6] = [
        Tool::Claude,
        Tool::Codex,
        Tool::Gemini,
        Tool::Cursor,
        Tool::Copilot,
        Tool::Opencode,
    ];

    fn spec(self) -> Spec {
        let (name, home_dir, skills_dir, command) = match self {
            Self::Claude => ("Claude Code", ".claude", ".claude/skills", "claude"),
            // Codex reads user skills from the folder agents share, not its own config folder.
            Self::Codex => ("Codex", ".codex", ".agents/skills", "codex"),
            Self::Gemini => ("Gemini CLI", ".gemini", ".gemini/skills", "gemini"),
            Self::Cursor => ("Cursor", ".cursor", ".cursor/skills", "cursor-agent"),
            Self::Copilot => ("Copilot CLI", ".copilot", ".copilot/skills", "copilot"),
            Self::Opencode => (
                "OpenCode",
                ".config/opencode",
                ".config/opencode/skill",
                "opencode",
            ),
        };
        Spec {
            name,
            home_dir,
            skills_dir,
            command,
        }
    }

    pub fn name(self) -> &'static str {
        self.spec().name
    }

    /// Its skills folder.
    pub fn skills_dir(self, home: &Path) -> PathBuf {
        home.join(self.spec().skills_dir)
    }

    /// Installed here: its config folder exists or its command is on PATH.
    pub fn present(self, home: &Path) -> bool {
        let spec = self.spec();
        home.join(spec.home_dir).is_dir() || on_path(spec.command)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Every skill matches this CLI's copy.
    Current,
    /// Some skills are missing, older or edited.
    Outdated,
    Missing,
}

/// The set's state in one tool's skills folder.
pub fn state(skills_dir: &Path) -> State {
    let found: Vec<Option<bool>> = SKILLS
        .iter()
        .map(|(name, text)| {
            std::fs::read_to_string(skills_dir.join(name).join("SKILL.md"))
                .ok()
                .map(|on_disk| on_disk == *text)
        })
        .collect();
    if found.iter().all(|f| *f == Some(true)) {
        State::Current
    } else if found.iter().all(Option::is_none) {
        State::Missing
    } else {
        State::Outdated
    }
}

fn on_path(command: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(command).is_file()))
}

/// `~/...` for display.
fn tilde(path: &Path, home: &Path) -> String {
    path.strip_prefix(home).map_or_else(
        |_| path.display().to_string(),
        |rest| format!("~/{}", rest.display()),
    )
}

pub fn home() -> anyhow::Result<PathBuf> {
    cortadis_daemon_protocol::paths::home_dir()
        .ok_or_else(|| anyhow::anyhow!("no home directory for this user"))
}

/// With `--link`, the one copy every tool's skills folder points to.
pub fn shared_dir(home: &Path) -> PathBuf {
    cortadis_daemon_protocol::paths::shared_skills_dir(home)
}

/// Every skill in `skills_dir` is a symlink to the shared copy.
pub fn linked(skills_dir: &Path, home: &Path) -> bool {
    let shared = shared_dir(home);
    SKILLS.iter().all(|(name, _)| {
        std::fs::read_link(skills_dir.join(name)).is_ok_and(|to| to == shared.join(name))
    })
}

/// Make room for a skill at `path`: drop a symlink, or a folder that is a Cortadis skill
/// of that name. Anything else is someone's own and is left alone, with an error.
fn clear(path: &Path, name: &str) -> anyhow::Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() {
        std::fs::remove_file(path)?;
        return Ok(());
    }
    let ours = std::fs::read_to_string(path.join("SKILL.md"))
        .is_ok_and(|t| t.starts_with(&format!("---\nname: {name}\n")));
    if !ours {
        anyhow::bail!(
            "{} isn't a Cortadis skill; move it and run setup again",
            path.display()
        );
    }
    std::fs::remove_dir_all(path)?;
    Ok(())
}

/// Point each of the tool's skills at the shared copy, writing that copy first.
fn link_skills(skills_dir: &Path, home: &Path) -> anyhow::Result<()> {
    let shared = shared_dir(home);
    write_skills(&shared)?;
    std::fs::create_dir_all(skills_dir)?;
    for (name, _) in SKILLS {
        let path = skills_dir.join(name);
        if std::fs::read_link(&path).is_ok_and(|to| to == shared.join(name)) {
            continue;
        }
        clear(&path, name)?;
        std::os::unix::fs::symlink(shared.join(name), &path)?;
    }
    Ok(())
}

/// Write each skill as real files, through a temporary file so a reader never sees half
/// a skill. A symlink left by `--link` is replaced, not written through.
fn write_skills(skills_dir: &Path) -> anyhow::Result<()> {
    for (name, text) in SKILLS {
        let dir = skills_dir.join(name);
        if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
            std::fs::remove_file(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join(".SKILL.md.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, dir.join("SKILL.md"))?;
    }
    Ok(())
}

pub async fn run(ctx: &Ctx, only: Vec<Tool>, yes: bool, link: bool) -> anyhow::Result<()> {
    let home = home()?;
    // In a terminal with no --tool and no --yes, pick from a checklist of every tool,
    // with the installed ones ticked. Confirming the checklist is the yes.
    let interactive = only.is_empty()
        && !yes
        && !ctx.json
        && std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal();
    let targets: Vec<Tool> = if !only.is_empty() {
        only
    } else if interactive {
        let items = Tool::ALL
            .iter()
            .map(|t| {
                let path = t.skills_dir(&home);
                let what = match state(&path) {
                    State::Current if linked(&path, &home) == link => "up to date",
                    State::Current => {
                        if link {
                            "will link"
                        } else {
                            "will copy"
                        }
                    }
                    State::Outdated => "will update",
                    State::Missing if t.present(&home) => "will install",
                    State::Missing => "not detected",
                };
                crate::menu::Item {
                    label: t.name().to_owned(),
                    detail: format!("{what} · {}", tilde(&path, &home)),
                    checked: t.present(&home),
                }
            })
            .collect();
        let title = if link {
            "Link the Cortadis skills for:"
        } else {
            "Install the Cortadis skills for:"
        };
        match crate::menu::checklist(title, items)? {
            None => {
                crate::out!("{}", ui::info("Cancelled; nothing written."));
                return Ok(());
            }
            Some(picked) => Tool::ALL
                .into_iter()
                .zip(picked)
                .filter(|(_, on)| *on)
                .map(|(t, _)| t)
                .collect(),
        }
    } else {
        Tool::ALL.into_iter().filter(|t| t.present(&home)).collect()
    };
    if interactive && targets.is_empty() {
        crate::out!("{}", ui::info("Nothing selected; nothing written."));
        return Ok(());
    }
    if targets.is_empty() {
        let out = json!({ "installed": [], "reason": "no supported coding agent found" });
        return ctx.output(&out, || {
            crate::out!(
                "{}",
                ui::warn(format!(
                    "No supported coding agent found (Claude Code, Codex, Gemini CLI, Cursor, Copilot CLI, OpenCode). Pick one with {}.",
                    ui::cmd("cortadis setup --tool claude")
                ))
            );
        });
    }

    let plan: Vec<(Tool, PathBuf, State)> = targets
        .into_iter()
        .map(|t| {
            let path = t.skills_dir(&home);
            let st = state(&path);
            (t, path, st)
        })
        .collect();
    // Done means current and in the mode asked for, so --link turns copies into links
    // and a plain setup turns links back into copies.
    let done = |path: &Path, st: State| st == State::Current && linked(path, &home) == link;
    let todo: Vec<&(Tool, PathBuf, State)> = plan
        .iter()
        .filter(|(_, path, st)| !done(path, *st))
        .collect();

    if !ctx.json {
        let names: Vec<&str> = SKILLS.iter().map(|(n, _)| *n).collect();
        crate::out!(
            "{} {}",
            ui::paint(ui::STRONG, "Cortadis skills"),
            ui::muted(names.join(", "))
        );
        if link {
            crate::out!(
                "  {} {}",
                ui::muted("linked to one copy in"),
                ui::muted(shared_dir(&home).display())
            );
        }
        for (tool, path, st) in &plan {
            let (mark, what) = if done(path, *st) {
                (
                    ui::paint(ui::OK, ui::sym::OK),
                    ui::muted(if link { "linked" } else { "up to date" }),
                )
            } else if *st == State::Current {
                // Current, but in the other mode.
                (
                    ui::paint(ui::WARN, "↻"),
                    ui::paint(ui::WARN, if link { "link" } else { "copy" }),
                )
            } else if *st == State::Outdated {
                (
                    ui::paint(ui::WARN, "↻"),
                    ui::paint(ui::WARN, if link { "update, link" } else { "update" }),
                )
            } else {
                (
                    ui::paint(ui::CMD, "+"),
                    ui::paint(ui::CMD, if link { "link" } else { "install" }),
                )
            };
            crate::out!(
                "  {mark} {:<12} {what}  {}",
                tool.name(),
                ui::muted(path.display())
            );
        }
    }

    if todo.is_empty() {
        let out = json!({ "installed": [], "current": plan.iter().map(|(t, _, _)| t).collect::<Vec<_>>() });
        return ctx.output(&out, || crate::out!("{}", ui::ok("Nothing to do.")));
    }

    if !yes && !interactive {
        // Never write without asking. With no one to ask (an agent, a script, CI), stop
        // and say how to agree up front.
        if !std::io::stdin().is_terminal() || ctx.json {
            anyhow::bail!("setup writes to your home folder; run it in a terminal, or pass --yes");
        }
        crate::err!("");
        anstream::eprint!(
            "  Write {}? {} ",
            if todo.len() == 1 { "it" } else { "them" },
            ui::muted("[Y/n]")
        );
        std::io::stderr().flush()?;
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        if !matches!(
            answer.trim().to_ascii_lowercase().as_str(),
            "" | "y" | "yes"
        ) {
            crate::out!("{}", ui::info("Left as it was."));
            return Ok(());
        }
    }

    let mut installed = Vec::new();
    for (tool, path, _) in &todo {
        if link {
            link_skills(path, &home)?;
        } else {
            write_skills(path)?;
        }
        installed.push(json!({ "tool": tool, "path": path, "linked": link }));
    }
    let signed_in = ctx.creds().ok().and_then(|c| c.token).is_some();
    ctx.output(
        &json!({ "installed": installed, "signed_in": signed_in }),
        || {
            for (tool, _, _) in &todo {
                crate::out!(
                    "{}",
                    ui::ok(format!(
                        "{} for {}",
                        if link { "Linked" } else { "Installed" },
                        tool.name()
                    ))
                );
            }
            if !signed_in {
                crate::out!(
                    "{}",
                    ui::info(format!("Next: {}", ui::cmd("cortadis login")))
                );
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_skill_has_matching_frontmatter_and_the_core_names_the_rest() {
        for (name, text) in SKILLS {
            assert!(
                text.starts_with(&format!("---\nname: {name}\ndescription: ")),
                "{name}"
            );
        }
        let core = SKILLS[0].1;
        for (name, _) in &SKILLS[1..] {
            assert!(
                core.contains(&format!("`{name}`")),
                "the core doesn't point to {name}"
            );
        }
    }

    #[test]
    fn codex_skills_go_where_codex_reads_them() {
        // Codex lists `~/.agents/skills` as its user skill root; it never reads `~/.codex/skills`.
        let home = Path::new("/home/me");
        assert_eq!(Tool::Codex.skills_dir(home), home.join(".agents/skills"));
    }

    #[test]
    fn links_point_at_one_copy_and_switch_back_to_copies() {
        let home = std::env::temp_dir().join(format!("cortadis-link-{}", std::process::id()));
        let dir = Tool::Claude.skills_dir(&home);
        link_skills(&dir, &home).unwrap();
        assert!(linked(&dir, &home));
        assert_eq!(state(&dir), State::Current);
        // Copies again: real folders, and the shared copy is untouched.
        write_skills(&dir).unwrap();
        assert!(!linked(&dir, &home));
        assert_eq!(state(&dir), State::Current);
        assert_eq!(state(&shared_dir(&home)), State::Current);
        // Someone else's folder under a skill's name is never removed.
        let mine = dir.join("cortadis-mail");
        std::fs::remove_dir_all(&mine).unwrap();
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::write(mine.join("SKILL.md"), "---\nname: something-else\n").unwrap();
        assert!(link_skills(&dir, &home).is_err());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn writes_the_set_then_reports_current_and_spots_an_old_one() {
        let home = std::env::temp_dir().join(format!("cortadis-setup-{}", std::process::id()));
        let dir = Tool::Gemini.skills_dir(&home);
        assert_eq!(state(&dir), State::Missing);
        write_skills(&dir).unwrap();
        assert_eq!(state(&dir), State::Current);
        std::fs::write(dir.join("cortadis-mail").join("SKILL.md"), "old").unwrap();
        assert_eq!(state(&dir), State::Outdated);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
