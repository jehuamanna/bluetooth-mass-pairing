//! Thin wrapper around running external CLI tools (`pactl`, `bluetoothctl`).

use std::process::Command;

/// Run `prog args...` and return stdout on success, or a readable error.
pub fn run(prog: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(prog)
        .args(args)
        .output()
        .map_err(|e| format!("failed to start {prog}: {e}"))?;

    let stdout = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    if out.status.success() {
        Ok(stdout)
    } else {
        let stderr = strip_ansi(&String::from_utf8_lossy(&out.stderr));
        let detail = if stderr.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            stderr.trim().to_string()
        };
        Err(format!("{prog} {}: {detail}", args.join(" ")))
    }
}

/// bluetoothctl sometimes colours its output; remove ANSI escape sequences.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                // Skip until the final byte of the CSI sequence.
                for c2 in chars.by_ref() {
                    if c2.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if c != '\u{1}' && c != '\u{2}' {
            out.push(c);
        }
    }
    out
}
