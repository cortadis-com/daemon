//! The binary of each flavor: its name, version line and default folder.

#![cfg(unix)]

mod common;

use std::process::Command;

use cortadis_daemon_protocol::FLAVOR;

#[test]
fn version_names_the_flavor() {
    let out = Command::new(common::bin())
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    let v = String::from_utf8(out.stdout).unwrap();
    if cfg!(feature = "dev") {
        assert!(v.starts_with("cortadisd-dev "), "{v}");
        assert!(v.contains("development"), "{v}");
    } else {
        assert!(v.starts_with("cortadisd "), "{v}");
        assert!(v.contains("production"), "{v}");
    }
}

#[test]
fn help_names_the_default_folder() {
    let out = Command::new(common::bin()).arg("--help").output().unwrap();
    let h = String::from_utf8(out.stdout).unwrap();
    assert!(
        h.contains(&format!("(default ~/.config/{})", FLAVOR.dir_name)),
        "{h}"
    );
    assert_eq!(h.contains("cortadis.dev"), cfg!(feature = "dev"), "{h}");
}

/// `cargo build --features dev` also builds the `cortadisd` target; that
/// binary must not run as the production daemon.
#[cfg(feature = "dev")]
#[test]
fn dev_build_refuses_the_production_name() {
    let out = Command::new(env!("CARGO_BIN_EXE_cortadisd"))
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let e = String::from_utf8(out.stderr).unwrap();
    assert!(e.contains("run cortadisd-dev instead"), "{e}");
}
