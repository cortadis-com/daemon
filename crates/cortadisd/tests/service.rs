#![cfg(unix)]
//! The login service end to end, with a recording runner instead of
//! launchctl / systemctl and HOME in a scratch folder.

mod common;

use std::time::Duration;

use common::*;
use cortadis_daemon_protocol::methods::{
    DaemonStatus, ServiceInstall, ServiceStatus, ServiceUninstall,
};
use cortadis_daemon_protocol::service::{
    InstallParams, LAUNCHD_LABEL, SYSTEMD_UNIT, ServiceManager,
};

fn unit_path(home: &Home) -> std::path::PathBuf {
    if cfg!(target_os = "macos") {
        home.0
            .join("userhome/Library/LaunchAgents")
            .join(format!("{LAUNCHD_LABEL}.plist"))
    } else {
        home.0
            .join("userhome/.config/systemd/user")
            .join(SYSTEMD_UNIT)
    }
}

fn manager() -> ServiceManager {
    if cfg!(target_os = "macos") {
        ServiceManager::Launchd
    } else {
        ServiceManager::Systemd
    }
}

#[test]
fn service_methods_over_the_api() {
    let home = Home::new();
    let user_home = home.0.join("userhome");
    std::fs::create_dir_all(&user_home).unwrap();
    let rec = home.0.join("commands.txt");
    let rec_env = format!("record:{}", rec.display());
    let d = TestDaemon::start_with(
        home,
        &[
            ("HOME", user_home.to_str().unwrap()),
            ("XDG_CONFIG_HOME", ""),
            ("CORTADIS_SERVICE_RUNNER", &rec_env),
        ],
    );
    let mut c = d.client();

    let st = c.call::<ServiceStatus>(&()).unwrap();
    assert!(!st.installed);
    assert_eq!(st.manager, manager());

    let st = c
        .call::<ServiceInstall>(&InstallParams {
            exe: Some(bin().into()),
        })
        .unwrap();
    assert!(st.installed);
    let unit = std::fs::read_to_string(unit_path(&d.home)).unwrap();
    let exe = std::fs::canonicalize(bin()).unwrap();
    assert!(unit.contains(&exe.display().to_string()), "{unit}");
    assert!(unit.contains(&d.home.0.display().to_string()), "{unit}");
    assert_eq!(st.exe.as_deref(), Some(exe.to_str().unwrap()));
    let cmds = std::fs::read_to_string(&rec).unwrap();
    if cfg!(target_os = "macos") {
        assert!(cmds.contains("launchctl bootstrap gui/"), "{cmds}");
    } else {
        assert!(
            cmds.contains(&format!("systemctl --user enable {SYSTEMD_UNIT}")),
            "{cmds}"
        );
    }

    let st = c.call::<ServiceUninstall>(&Default::default()).unwrap();
    assert!(!st.installed);
    assert!(!unit_path(&d.home).exists());
    // The foreground daemon is not the service, so it keeps running.
    std::thread::sleep(Duration::from_millis(700));
    c.call::<DaemonStatus>(&()).unwrap();
}

#[test]
fn service_subcommand_without_a_daemon() {
    let home = Home::new();
    let user_home = home.0.join("userhome");
    std::fs::create_dir_all(&user_home).unwrap();
    let rec = home.0.join("commands.txt");
    let out = command(&home.0)
        .env("HOME", &user_home)
        .env("XDG_CONFIG_HOME", "")
        .env(
            "CORTADIS_SERVICE_RUNNER",
            format!("record:{}", rec.display()),
        )
        .args(["service", "install", "--exe", bin()])
        .stdout(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let st: cortadis_daemon_protocol::service::ServiceStatus =
        serde_json::from_slice(&out.stdout).unwrap();
    assert!(st.installed);
    assert!(unit_path(&home).exists());

    let out = command(&home.0)
        .env("HOME", &user_home)
        .env("XDG_CONFIG_HOME", "")
        .env(
            "CORTADIS_SERVICE_RUNNER",
            format!("record:{}", rec.display()),
        )
        .args(["service", "bogus"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn service_mode_waits_for_the_running_daemon() {
    let d = TestDaemon::start();
    let first = d.pid();
    let mut waiting = command(&d.home.0).arg("--service").spawn().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(waiting.try_wait().unwrap().is_none(), "service mode exited");

    let (home, st) = d.stop();
    assert!(st.success());
    let pid = wait_for(10, || {
        let (mut c, _) =
            cortadis_daemon_protocol::client::Client::connect(home.socket(), "t").ok()?;
        c.call::<DaemonStatus>(&()).ok().map(|s| s.pid)
    });
    assert_ne!(pid, first);
    assert_eq!(pid, waiting.id());
    // SAFETY: plain kill(2) on our own child.
    unsafe { libc::kill(waiting.id() as i32, libc::SIGTERM) };
    assert!(waiting.wait().unwrap().success());
}
