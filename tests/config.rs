// Exercise the real CLI through validation, before it acquires a tty or starts a backend.
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Command,
};

fn error(home: &Path, options: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_corral"))
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_DATA_HOME", home)
        .env("XDG_STATE_HOME", home)
        .env("XDG_CACHE_HOME", home)
        .env("XDG_RUNTIME_DIR", home)
        .env("HC_SOCKET", home.join("core.sock"))
        .env("REX_SERVER", home.join("rex.sock"))
        .args(["--no-update-check"])
        .args(options)
        .output()
        .unwrap();
    assert!(!output.status.success());
    String::from_utf8(output.stderr).unwrap()
}

fn check(config: &str, options: &[&str]) -> String {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("corral")).unwrap();
    fs::write(root.path().join("corral/config.toml"), config).unwrap();
    error(root.path(), options)
}

#[test]
fn connection_names_checked_before_any_connection_or_override() {
    for (section, flag) in [("ssh", "--ssh"), ("sockets", "--socket")] {
        let config = "backends = ['spare=rex','work=rex']";
        let bad = format!("{config}\n[{section}]\nwrok='devbox'");
        for message in [
            check(&bad, &[]),
            check(&bad, &["--backend", "rex"]),
            check(config, &[flag, "wrok=devbox"]),
        ] {
            assert!(
                message.contains("wrok") && message.contains("Did you mean \"work\""),
                "{message}"
            );
        }
        for options in [
            vec![flag, "work=a", flag, "work=b"],
            vec![flag, "work= "],
            vec![flag, "work="],
            vec![flag, "=value"],
            vec!["--demo", flag, "work=devbox"],
        ] {
            let message = check(config, &options);
            assert!(
                !message.contains("interactive terminal"),
                "{options:?}: {message}"
            );
        }
    }
    let overrides = check(
        "backends=['work=rex']\n[sockets]\nwork='/old'\n[ssh]\nwork='host'",
        &["--socket", "work=/new", "--ssh", "work=other"],
    );
    assert!(overrides.contains("interactive terminal"), "{overrides}");
}

#[test]
fn invalid_options_are_never_silently_defaulted() {
    for config in [
        "prefix=1",
        "prefix=''",
        "prefix='ctrl-['",
        "prefix='ctrl-i'",
        "prefix='ctrl-m'",
        "log='false'",
        "update_check=1",
        "sidebar_width=false",
        "sidebar_width=-1",
        "sidebar_width=65536",
        "backends='rex'",
        "backends=[]",
        "backends=['']",
        "backends=[' =rex']",
        "backends=[' rex=rex']",
        "backends=['x=rex','x=herdr-core']",
        "backends=['work=']",
        "backends=['other']",
        "backends=['wo\u{202e}rk=rex']",
        "unknown=1",
        "log=true\nlog=false",
        "[socket]",
        "[sockets]\nrex=3",
        "[sockets]\nrex=''",
        "[sockets]\nrex='  '",
        "[sockets]\nrex='x'\nrex='y'",
        "[ssh]\nrex=true",
        "[ssh]\nrex=''",
        "[ssh]\nrex='-unsafe'",
        "[ssh]\nrex='host'\n[sockets]\nrex='/has:colon'",
        "sidebar='yes'",
        "accent='teal'",
        "[ssh]\nrex='host'\n[sockets]\nrex='~/local'",
    ] {
        let message = check(config, &[]);
        assert!(
            !message.contains("interactive terminal"),
            "{config}: {message}"
        );
    }
    let message = check(
        "sidebar=false\naccent='plain'\n[ssh]\nrex='found-automatically'",
        &[],
    );
    assert!(message.contains("interactive terminal"), "{message}");
    let message = check(
        "sidebar_width=0\nlog=false\nupdate_check=false\nprefix='C-a'",
        &[],
    );
    assert!(message.contains("interactive terminal"), "{message}");
}

#[test]
fn missing_and_broken_config_files_are_distinct() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("corral/config.toml");
    assert!(error(root.path(), &[]).contains("interactive terminal"));
    fs::create_dir_all(&path).unwrap();
    assert!(error(root.path(), &[]).contains(path.to_str().unwrap()));
    fs::remove_dir(&path).unwrap();
    symlink("missing", &path).unwrap();
    assert!(error(root.path(), &[]).contains(path.to_str().unwrap()));
    fs::remove_file(&path).unwrap();
    fs::write(&path, [0xff]).unwrap();
    assert!(error(root.path(), &[]).contains(path.to_str().unwrap()));
    fs::write(&path, "log=true").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&path).is_err() {
        assert!(error(root.path(), &[]).contains(path.to_str().unwrap()));
    }
}
