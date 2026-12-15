//! Local script execution for hooks and trigger actions.

use crate::events::{Level, Runtime};

#[derive(Clone, Debug)]
pub struct ScriptOutput {
    pub success: bool,
    pub code: Option<i32>,
    pub output: String,
}

/// Run `sh -c <command>` with extra environment variables and capture output.
pub fn run_script(command: &str, env: &[(String, String)]) -> ScriptOutput {
    let result = std::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output();
    match result {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stderr.trim().is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&stderr);
            }
            ScriptOutput {
                success: out.status.success(),
                code: out.status.code(),
                output: text.trim_end().to_owned(),
            }
        }
        Err(err) => ScriptOutput {
            success: false,
            code: None,
            output: format!("failed to spawn sh: {err}"),
        },
    }
}

/// Run a hook and append its output to the shared event log.
/// Returns true when the hook exited with status 0.
pub fn run_hook(
    event: &str,
    command: &str,
    env: &[(String, String)],
    rt: &Runtime,
    session: &str,
) -> bool {
    rt.events
        .push(session, Level::Hook, format!("[{event}] {command}"));
    let result = run_script(command, env);
    for line in result.output.lines().take(200) {
        rt.events.push(
            session,
            if result.success {
                Level::Hook
            } else {
                Level::Error
            },
            format!("[{event}] {line}"),
        );
    }
    if !result.success {
        rt.events.push(
            session,
            Level::Error,
            format!(
                "[{event}] хук завершился с кодом {}",
                result
                    .code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "сигнал".into())
            ),
        );
    }
    result.success
}

/// Decode the escape sequences accepted in macro `raw` strings.
pub fn decode_escapes(input: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        match chars.next() {
            Some('n') => out.push(b'\n'),
            Some('r') => out.push(b'\r'),
            Some('t') => out.push(b'\t'),
            Some('e') => out.push(0x1b),
            Some('\\') => out.push(b'\\'),
            Some('x') => {
                let mut hex = String::new();
                for _ in 0..2 {
                    match chars.peek() {
                        Some(c) if c.is_ascii_hexdigit() => {
                            hex.push(*c);
                            chars.next();
                        }
                        _ => break,
                    }
                }
                if let Ok(value) = u8::from_str_radix(&hex, 16) {
                    out.push(value);
                } else {
                    out.extend_from_slice(b"\\x");
                    out.extend_from_slice(hex.as_bytes());
                }
            }
            Some(other) => {
                out.push(b'\\');
                let mut buf = [0u8; 4];
                out.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
            None => out.push(b'\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_common_escapes() {
        assert_eq!(decode_escapes("a\\x03b"), b"a\x03b".to_vec());
        assert_eq!(decode_escapes("\\e[1m"), b"\x1b[1m".to_vec());
        assert_eq!(decode_escapes("\\n\\r\\t\\\\"), b"\n\r\t\\".to_vec());
        assert_eq!(decode_escapes("привет"), "привет".as_bytes().to_vec());
    }

    #[test]
    fn runs_script_with_env_and_reports_exit() {
        let result = run_script(
            "printf '%s' \"$BLAZAR_TEST\"",
            &[("BLAZAR_TEST".into(), "ok".into())],
        );
        assert!(result.success);
        assert_eq!(result.output, "ok");

        let failed = run_script("exit 7", &[]);
        assert!(!failed.success);
        assert_eq!(failed.code, Some(7));
    }
}
