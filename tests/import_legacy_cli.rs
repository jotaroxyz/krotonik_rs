use std::process::Command;

#[test]
fn usage_requires_one_directory_or_standalone_help() {
    let usage = b"usage: import_legacy <directory>\n";
    for (args, help) in [
        (&[][..], false),
        (&["legacy", "extra"][..], false),
        (&["--help", "legacy"][..], false),
        (&["-h"][..], true),
        (&["--help"][..], true),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_import_legacy"))
            .args(args)
            .env("DATABASE_URL", "invalid")
            .output()
            .unwrap();

        assert_eq!(output.status.success(), help, "{args:?}");
        if help {
            assert_eq!(output.stdout, usage, "{args:?}");
            assert!(output.stderr.is_empty(), "{args:?}");
        } else {
            assert!(output.stdout.is_empty(), "{args:?}");
            assert_eq!(output.stderr, usage, "{args:?}");
        }
    }
}

#[test]
fn directory_argument_reaches_database_url_validation() {
    let output = Command::new(env!("CARGO_BIN_EXE_import_legacy"))
        .arg("legacy")
        .env("DATABASE_URL", "invalid")
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Missing or invalid DATABASE_URL"),
        "{stderr}",
    );
}
