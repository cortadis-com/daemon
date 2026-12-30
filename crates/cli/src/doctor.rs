//! `cortadis doctor`: check this machine's setup and say how to fix what's off.
//!
//! Each check is ok, a warning (works, could be better) or a failure (something won't
//! work). It exits 1 only on a failure, so agents and scripts can gate on it, and
//! `--json` gives them the same report as data.

use crate::setup::{self, State, Tool};
use crate::{Ctx, ui};
use serde::Serialize;
use std::time::Duration;

#[derive(Serialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Serialize)]
struct Check {
    check: &'static str,
    level: Level,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

fn check(check: &'static str, level: Level, detail: impl Into<String>, fix: Option<&str>) -> Check {
    Check {
        check,
        level,
        detail: detail.into(),
        fix: fix.map(str::to_owned),
    }
}

async fn api_up(api_url: &str) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    match client.get(format!("{api_url}/healthz")).send().await {
        Ok(r) if r.status().is_success() => Ok(()),
        Ok(r) => Err(format!("answered {}", r.status())),
        Err(e) if e.is_timeout() => Err("no answer within 5s".into()),
        Err(e) if e.is_connect() => Err("couldn't connect".into()),
        Err(e) => Err(e.to_string()),
    }
}

pub async fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let mut checks = Vec::new();

    // The server.
    let up = api_up(&ctx.api_url).await;
    checks.push(match &up {
        Ok(()) => check("server", Level::Ok, &ctx.api_url, None),
        Err(why) => check(
            "server",
            Level::Fail,
            format!("{} ({why})", ctx.api_url),
            Some(if cfg!(feature = "dev") {
                "check your connection, or pick another server with --env dev|local"
            } else {
                "check your connection"
            }),
        ),
    });

    // Signed in, and the session still works.
    let creds = ctx.creds()?;
    checks.push(match (&creds.token, &up) {
        (None, _) => check(
            "sign-in",
            Level::Fail,
            "not signed in",
            Some("cortadis login"),
        ),
        (Some(_), Err(_)) => check(
            "sign-in",
            Level::Warn,
            "a session is stored; the server didn't answer to check it",
            None,
        ),
        (Some(_), Ok(())) => match ctx.person()?.get("/me").await {
            Ok(me) => {
                let handle = crate::rooms::at(crate::api::str_of(&me, "handle"));
                check("sign-in", Level::Ok, format!("signed in as {handle}"), None)
            }
            Err(_) => check(
                "sign-in",
                Level::Fail,
                "the stored session no longer works",
                Some("cortadis login"),
            ),
        },
    });

    // Agent tokens on this machine.
    let n = creds.agents.len();
    checks.push(if n == 0 {
        check(
            "agents",
            Level::Warn,
            "no agent tokens stored",
            Some("cortadis agent create <name>, then cortadis claude"),
        )
    } else {
        let names: Vec<&str> = creds.agents.keys().map(String::as_str).collect();
        check(
            "agents",
            Level::Ok,
            format!("{n} stored: {}", names.join(", ")),
            None,
        )
    });

    // Claude Code, which `cortadis claude` and `agent up` run.
    let home = setup::home()?;
    checks.push(if Tool::Claude.present(&home) {
        check("claude", Level::Ok, "Claude Code is installed", None)
    } else {
        check(
            "claude",
            Level::Warn,
            "Claude Code not found; `cortadis claude` and `agent up` need it",
            Some("https://claude.com/claude-code"),
        )
    });

    // The skills, per coding agent that's here.
    for tool in Tool::ALL {
        if !tool.present(&home) {
            continue;
        }
        let name = tool.name();
        checks.push(match setup::state(&tool.skills_dir(&home)) {
            State::Current => check("skills", Level::Ok, format!("{name}: up to date"), None),
            State::Outdated => check(
                "skills",
                Level::Warn,
                format!("{name}: older than this CLI's"),
                Some("cortadis setup"),
            ),
            State::Missing => check(
                "skills",
                Level::Warn,
                format!("{name}: not installed"),
                Some("cortadis setup"),
            ),
        });
    }

    let failed = checks.iter().any(|c| c.level == Level::Fail);
    if ctx.json {
        crate::out!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "ok": !failed, "checks": checks }))?
        );
    } else {
        for c in &checks {
            let (mark, style) = match c.level {
                Level::Ok => (ui::sym::OK, ui::OK),
                Level::Warn => (ui::sym::WARN, ui::WARN),
                Level::Fail => (ui::sym::ERR, ui::ERR),
            };
            crate::out!("{} {:<20} {}", ui::paint(style, mark), c.check, c.detail);
            if let Some(fix) = &c.fix {
                crate::out!(
                    "  {:<20} {} {}",
                    "",
                    ui::muted("fix:"),
                    ui::paint(ui::CMD, fix)
                );
            }
        }
        crate::out!();
        crate::out!(
            "{}",
            if failed {
                ui::error("something above needs fixing")
            } else {
                ui::ok("ready")
            }
        );
    }
    if failed {
        std::process::exit(1);
    }
    Ok(())
}
