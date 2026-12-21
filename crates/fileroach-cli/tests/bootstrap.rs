use std::process::{Command, Output};

fn cli(args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_fileroach"))
        .args(args)
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", dir.path())
        .env("PATH", dir.path())
        .env("FILEROACH_STATE_DIR", dir.path().join("state"))
        .output()
        .unwrap();
    assert_eq!(dir.path().read_dir().unwrap().count(), 0, "{args:?}");
    output
}

fn help(args: &[&str]) -> String {
    let out = cli(args);
    assert!(out.status.success(), "{args:?} {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn help_matches_the_selected_scheme() {
    let overview = help(&["bootstrap", "--help"]);
    assert_eq!(overview, help(&["help", "bootstrap"]));
    assert!(overview.contains("Set up a peer or store"));
    for (scheme, example, flags) in [
        ("ssh://", "ssh://box/work", &["--port", "--peer"][..]),
        (
            "vercel-sandbox://",
            "vercel-sandbox://build/work",
            &["--port", "--peer", "--scope", "--project", "--add-root"],
        ),
        ("s3://", "s3://my-bucket", &["--region"]),
        ("vercel-blob://", "vercel-blob://store_AbC", &[]),
    ] {
        assert!(overview.contains(scheme));
        let text = help(&["bootstrap", scheme, "--help"]);
        assert_eq!(text, help(&["bootstrap", example, "--help"]));
        let options = text
            .split_once("Options:\n")
            .unwrap()
            .1
            .split("\n\n")
            .next()
            .unwrap();
        for flag in ["--config", "--root", "--json"] {
            assert!(options.contains(flag), "{scheme} {flag}");
        }
        for flag in [
            "--port",
            "--peer",
            "--scope",
            "--project",
            "--add-root",
            "--region",
            "--remote-dir",
            "--access",
        ] {
            assert_eq!(
                options.split_whitespace().any(|s| s == flag),
                flags.contains(&flag),
                "{scheme} {flag}"
            );
        }
    }
}

#[test]
fn invalid_flags_fail_before_provisioning_and_explain_recovery() {
    for (args, hint) in [
        (&["s3://bucket", "--peer", "foo"][..], "--root NAME"),
        (
            &["vercel-blob://store_AbC", "--region", "us-east-1"],
            "vercel-blob:// --help",
        ),
        (
            &["vercel-blob://store_AbC", "--access", "private"],
            "Remove --access private",
        ),
        (&["ssh://host/path", "--remote-dir", "/path"], "in the URL"),
        (&["ssh://host/path", "--port", "0"], "ssh:// --help"),
        (&["vercel-sandbox://build/path"], "--scope"),
        (
            &["vercel-sandbox://build/path", "--scope", "team"],
            "--project",
        ),
        (
            &["ssh://host/path", "--add-root", "a", "b", "/c"],
            "ssh:// --help",
        ),
    ] {
        let out = cli(&[&["bootstrap"][..], args, &["--json"]].concat());
        assert_eq!(out.status.code(), Some(2), "{args:?} {out:?}");
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["type"], "error");
        assert!(json["message"].as_str().unwrap().contains(hint), "{json}");
    }
    let duplicate = cli(&["--config", "a", "bootstrap", "s3://bucket", "--config", "b"]);
    assert_eq!(duplicate.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("only once"));
}
