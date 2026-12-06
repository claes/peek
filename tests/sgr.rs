//! Process-level styled-text checks, including output from real Git and
//! GNU ls producers. The PTY integration check covers interactive man.

use std::io::Write;
use std::process::{Command, Output, Stdio};

fn peek(input: &[u8], args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_peek"))
        .args(["--sgr", "--print"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn styled_text_overrides_detection_and_plain_normalizes() {
    let input = b"\x1b[1;31mNAME\x1b[0m\n_\x08x\n\x1b[2J\x1b]52;c;bad\x07safe";
    let styled = peek(input, &["--color", "truecolor"]);
    let text = String::from_utf8(styled.stdout).unwrap();
    assert!(text.contains("\x1b[1m") && text.contains("\x1b[31m"));
    assert!(!text.contains("52;") && !text.contains("2J"));
    let plain = peek(input, &["--plain"]);
    assert_eq!(plain.stdout, b"NAME\nx\nsafe");
    assert_eq!(peek(b"{\"a\":1}", &["--plain"]).stdout, b"{\"a\":1}");
    assert_eq!(peek(b"\x1b[1mNAME\x1b[0m", &[]).stdout, b"NAME");
}

#[test]
fn conflicting_input_modes_are_rejected() {
    for args in [vec!["--raw"], vec!["--language", "rust"], vec!["--manual"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_peek"))
            .arg("--sgr")
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    }
}

#[test]
fn git_colored_diff_keeps_colors_and_visible_content() {
    let fixture = tempfile::tempdir().unwrap();
    let old = fixture.path().join("old.txt");
    let new = fixture.path().join("new.txt");
    std::fs::write(&old, "unchanged\nold value\n").unwrap();
    std::fs::write(&new, "unchanged\nnew value\n").unwrap();
    let output = Command::new("git")
        .args([
            "--no-pager",
            "-c",
            "color.ui=always",
            "-c",
            "color.diff.old=red",
            "-c",
            "color.diff.new=green",
            "diff",
            "--no-index",
            "--no-ext-diff",
            "--no-textconv",
        ])
        .arg(&old)
        .arg(&new)
        .output()
        .expect("Git must be available for integration tests");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.contains(&0x1b));
    let styled = String::from_utf8(peek(&output.stdout, &["--color", "truecolor"]).stdout).unwrap();
    assert!(styled.contains("\x1b[31m") && styled.contains("\x1b[32m"));
    let plain = String::from_utf8(peek(&output.stdout, &["--plain"]).stdout).unwrap();
    assert!(plain.contains("-old value") && plain.contains("+new value"));
    assert!(!plain.contains('\x1b'));
}

#[cfg(target_os = "linux")]
#[test]
fn gnu_ls_colored_listing_keeps_names_and_styles() {
    let fixture = tempfile::tempdir().unwrap();
    std::fs::create_dir(fixture.path().join("directory")).unwrap();
    std::fs::write(fixture.path().join("plain.txt"), "").unwrap();
    let output = Command::new("ls")
        .args(["--color=always", "--hyperlink=always", "-1"])
        .env("LS_COLORS", "di=01;34:fi=0:*.txt=32")
        .arg(fixture.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stdout.contains(&0x1b));
    let styled = String::from_utf8(peek(&output.stdout, &["--color", "truecolor"]).stdout).unwrap();
    assert!(styled.contains("\x1b[1m") && styled.contains("\x1b[34m"));
    assert!(styled.contains("\x1b]8;id=peek-") && styled.contains("file://"));
    assert_eq!(
        peek(&output.stdout, &["--plain"]).stdout,
        b"directory\nplain.txt\n"
    );
}

#[test]
fn links_print_in_all_styled_palettes_and_disappear_in_plain_output() {
    let input =
        b"\x1b]8;id=source;https://example.test/a;b\x07\x1b[1;31mlink\nnext\x1b]8;;\x1b\\\n";
    for palette in ["truecolor", "256", "16", "grayscale"] {
        let output = peek(input, &["--color", palette]);
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text.matches("\x1b]8;id=peek-").count(), 2);
        assert_eq!(text.matches("https://example.test/a;b").count(), 2);
        assert_eq!(text.matches("\x1b]8;;\x1b\\").count(), 2);
        assert!(text.ends_with('\n'));
    }
    for args in [vec!["--plain"], vec!["--color", "plain"], vec![]] {
        assert_eq!(peek(input, &args).stdout, b"link\nnext\n");
    }
}

#[test]
fn git_formatted_hyperlinks_keep_commit_labels_and_targets() {
    let output = Command::new("git")
        .args([
            "--no-pager",
            "log",
            "-1",
            "--format=%x1b]8;;https://example.test/commit/%H%x1b\\%h%x1b]8;;%x1b\\",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let styled = String::from_utf8(peek(&output.stdout, &["--color", "truecolor"]).stdout).unwrap();
    assert!(styled.contains("https://example.test/commit/"));
    let plain = peek(&output.stdout, &["--plain"]);
    assert!(!plain.stdout.contains(&0x1b));
    assert!(
        String::from_utf8(plain.stdout)
            .unwrap()
            .trim()
            .chars()
            .all(|c| c.is_ascii_hexdigit())
    );
}
