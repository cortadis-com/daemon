//! `login`, `logout` and `whoami`.

use crate::Ctx;
use crate::api::{self, Api};
use crate::ui;
use anyhow::{Context, bail};
use serde_json::{Value, json};
use std::time::Duration;

pub async fn login(ctx: &Ctx, dev: Option<String>) -> anyhow::Result<()> {
    let anon = Api::new(&ctx.api_url, None);
    // The default is production; say which server before a browser opens on it.
    if !ctx.json {
        #[cfg(not(feature = "dev"))]
        crate::err!(
            "{} {}",
            ui::info("Signing in to"),
            ui::paint(ui::STRONG, &ctx.api_url)
        );
        #[cfg(feature = "dev")]
        crate::err!(
            "{} {}  {}",
            ui::info("Signing in to"),
            ui::paint(ui::STRONG, &ctx.api_url),
            ui::muted("(--env local for an API on this machine)")
        );
    }
    let signed_in = match dev {
        Some(handle) => {
            let handle = handle.trim_start_matches('@');
            anon.post("/auth/dev", json!({ "handle": handle }))
                .await
                .context("dev sign-in (only a local API offers it)")?
        }
        None => device_flow(ctx, &anon).await?,
    };
    let token = api::str_of(&signed_in, "token");
    if token.is_empty() {
        bail!("sign-in returned no token");
    }
    let person = signed_in.get("person").cloned().unwrap_or(Value::Null);
    let mut creds = ctx.creds()?;
    creds.token = Some(token.to_owned());
    creds.handle = Some(
        api::str_of(&person, "handle")
            .trim_start_matches('@')
            .to_owned(),
    )
    .filter(|h| !h.is_empty());
    ctx.save(&creds)?;
    ctx.output(&person, || {
        let who = creds.handle.as_deref().unwrap_or("unknown");
        crate::out!(
            "{}",
            ui::ok(format!("Signed in as {}", ui::handle(&format!("@{who}"))))
        );
    })
}

async fn device_flow(ctx: &Ctx, anon: &Api) -> anyhow::Result<Value> {
    let start = anon.post("/auth/device", json!({})).await?;
    let device_code = api::str_of(&start, "device_code").to_owned();
    let complete = api::str_of(&start, "verification_uri_complete");
    let uri = api::str_of(&start, "verification_uri");
    let mut interval = start
        .get("interval")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .max(1);
    let expires_in = start
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(900);

    crate::err!(
        "{} {}",
        ui::info("Your code:"),
        ui::paint(ui::STRONG, api::str_of(&start, "user_code"))
    );
    crate::err!(
        "  Open {} and enter it, or go straight to:\n  {}",
        ui::paint(ui::CMD, uri),
        ui::paint(ui::CMD, complete)
    );
    if !ctx.json {
        open_browser(if complete.is_empty() { uri } else { complete });
    }
    crate::err!("{}", ui::muted("  Waiting for approval…"));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(expires_in);
    loop {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        if tokio::time::Instant::now() > deadline {
            bail!("the code expired; run `cortadis login` again");
        }
        match anon
            .post("/auth/device/poll", json!({ "device_code": device_code }))
            .await
        {
            Ok(done) => return Ok(done),
            Err(err) => match api::error_code(&err) {
                Some("authorization_pending") => {}
                Some("slow_down") => interval += 5,
                Some("expired_token") => bail!("the code expired; run `cortadis login` again"),
                _ => return Err(err),
            },
        }
    }
}

/// Best effort; the URL is printed either way.
fn open_browser(url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

pub async fn logout(ctx: &Ctx) -> anyhow::Result<()> {
    let mut creds = ctx.creds()?;
    let Some(token) = creds.token.take() else {
        crate::out!("{}", ui::info("Not signed in."));
        return Ok(());
    };
    // Revoke on the server too; forget the token locally even if that fails.
    if let Err(err) = Api::new(&ctx.api_url, Some(token))
        .delete("/sessions/current")
        .await
    {
        crate::err!(
            "{}",
            ui::warn(format!("could not revoke the session: {err}"))
        );
    }
    creds.handle = None;
    ctx.save(&creds)?;
    crate::out!("{}", ui::ok("Signed out."));
    Ok(())
}

pub async fn whoami(ctx: &Ctx) -> anyhow::Result<()> {
    let me = ctx.person()?.get("/me").await?;
    ctx.output(&me, || {
        let name = api::str_of(&me, "name");
        let handle = crate::rooms::at(api::str_of(&me, "handle"));
        let id = ui::muted(api::str_of(&me, "id"));
        if name.is_empty() {
            crate::out!("{} {id}", ui::handle(&handle));
        } else {
            crate::out!(
                "{} {} {id}",
                ui::paint(ui::STRONG, name),
                ui::handle(&handle)
            );
        }
    })
}
