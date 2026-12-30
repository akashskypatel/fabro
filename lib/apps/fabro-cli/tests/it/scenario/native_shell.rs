//! Native Windows counterparts to the POSIX shell command stages in the
//! scenario fixtures.
//!
//! On Unix a Petri command stage runs under `bash`; Windows has no bash, and
//! WSL is not a test dependency. The fixtures express short, deterministic
//! shell snippets in their DOT graphs. On Windows we rewrite those snippets to
//! equivalent PowerShell stages (`language="powershell"`) that assert the same
//! file, exit-status, and gate behavior natively.

use regex::{Captures, Regex};

/// Escape a value embedded in a DOT double-quoted string attribute.
/// Graphviz DOT consumes `\<char>` as `<char>` for unrecognized escapes, so
/// raw Windows paths would silently lose their separators.
pub(super) fn escape_dot(value: &str) -> String {
    #[cfg(windows)]
    {
        value.replace('\\', r"\\").replace('"', r#"\""#)
    }
    #[cfg(not(windows))]
    {
        value.to_owned()
    }
}

/// Rewrite a DOT workflow's `script="..."` attributes to native PowerShell
/// stages on Windows. On Unix the graph is returned untouched.
pub(crate) fn native_dot(dot: &str) -> String {
    #[cfg(not(windows))]
    {
        dot.to_owned()
    }
    #[cfg(windows)]
    {
        let pattern = Regex::new(r#"script="((?:[^"\\]|\\.)*)""#).expect("valid DOT script regex");
        pattern
            .replace_all(dot, |caps: &Captures| {
                let unescaped = unescape_dot(&caps[1]);
                let powershell = shell_to_powershell(&unescaped);
                let escaped = powershell.replace('\\', r"\\").replace('"', r#"\""#);
                format!(r#"language="powershell", script="{escaped}""#)
            })
            .into_owned()
    }
}

#[cfg(windows)]
fn unescape_dot(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(next) = chars.next()
        {
            out.push(next);
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(windows)]
fn shell_to_powershell(script: &str) -> String {
    let script = script.trim();
    if script == "true" {
        return "exit 0".to_owned();
    }

    // Gate-wait loops (`while [ ! -f GATE ]; do sleep 0.05; done`) can appear
    // as the whole script or embedded between other statements. Replace them
    // with a semicolon-free placeholder before splitting the statement list.
    let gate_loop = Regex::new(r"while \[ ! -f ([^;]+) \]; do sleep 0\.05; done")
        .expect("valid gate loop regex");
    let mut placeholders: Vec<String> = Vec::new();
    let flattened = gate_loop
        .replace_all(script, |caps: &Captures| {
            let gate = escape_literal(caps[1].trim());
            let placeholder = format!("__FABRO_GATE_WAIT_{}__", placeholders.len());
            placeholders.push(format!(
                "while (-not (Test-Path -LiteralPath '{gate}')) {{ Start-Sleep -Milliseconds 50 }}"
            ));
            placeholder
        })
        .into_owned();

    // Structured `if [ ! -f MARKER ]; then ...; fi; ...` (flaky stage).
    let if_missing = Regex::new(r"if \[ ! -f ([^]]+) \]; then (.*?); fi")
        .expect("valid if-missing regex");
    let flattened = if_missing
        .replace_all(&flattened, |caps: &Captures| {
            let marker = escape_literal(caps[1].trim());
            let body = caps[2]
                .split(';')
                .map(str::trim)
                .map(statement)
                .collect::<Vec<_>>()
                .join("; ");
            let placeholder = format!("__FABRO_GATE_WAIT_{}__", placeholders.len());
            placeholders.push(format!(
                "if (-not (Test-Path -LiteralPath '{marker}')) {{ {body} }}"
            ));
            placeholder
        })
        .into_owned();

    let translated = flattened
        .split(" && ")
        .flat_map(|part| part.split(';'))
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
        .map(statement)
        .collect::<Vec<_>>()
        .join("; ");

    placeholders
        .into_iter()
        .enumerate()
        .fold(translated, |acc, (index, replacement)| {
            acc.replace(&format!("__FABRO_GATE_WAIT_{index}__"), &replacement)
        })
}

#[cfg(windows)]
fn statement(statement: &str) -> String {
    let statement = statement.trim();

    // `test "$(cat FILE)" = VALUE`
    let cat_eq = Regex::new(r#"^test "\$\(cat ([^)]+)\)" = (.+)$"#).expect("valid cat eq regex");
    if let Some(caps) = cat_eq.captures(statement) {
        return format!(
            "if ((Get-Content -Raw -LiteralPath '{}').Trim() -ne '{}') {{ exit 1 }}",
            escape_literal(caps[1].trim()),
            escape_literal(caps[2].trim())
        );
    }

    if let Some(file) = statement.strip_prefix("test -f ") {
        return format!(
            "if (-not (Test-Path -LiteralPath '{}')) {{ exit 1 }}",
            escape_literal(file.trim())
        );
    }

    // `echo VALUE > FILE` / `echo VALUE >> FILE` / `printf VALUE > FILE`
    let redirect = Regex::new(r"^(echo|printf) (.+?) (>|>>) (.+)$").expect("valid redirect regex");
    if let Some(caps) = redirect.captures(statement) {
        let value = escape_literal(caps[2].trim());
        let file = escape_literal(caps[4].trim());
        let content = if &caps[1] == "printf" {
            format!("'{value}'")
        } else {
            format!("('{value}' + [char]10)")
        };
        return if &caps[3] == ">>" {
            format!("[IO.File]::AppendAllText('{file}', {content})")
        } else {
            format!("[IO.File]::WriteAllText('{file}', {content})")
        };
    }

    if statement == "printf '%0136000d' 0" {
        return "[Console]::Write('0' * 136000)".to_owned();
    }

    if let Some(value) = statement.strip_prefix("echo ") {
        return format!("Write-Output '{}'", escape_literal(value.trim()));
    }

    if let Some(file) = statement.strip_prefix("touch ") {
        return format!(
            "New-Item -ItemType File -Force -Path '{}' | Out-Null",
            escape_literal(file.trim())
        );
    }

    if let Some(file) = statement.strip_prefix("cat > ") {
        return format!(
            "$input | Set-Content -LiteralPath '{}'",
            escape_literal(file.trim())
        );
    }

    if let Some(dir) = statement.strip_prefix("mkdir -p ") {
        let paths = dir
            .split_ascii_whitespace()
            .map(|path| format!("'{}'", escape_literal(path)))
            .collect::<Vec<_>>()
            .join(", ");
        return format!("New-Item -ItemType Directory -Force -Path {paths} | Out-Null");
    }

    if let Some(path) = statement.strip_prefix("rm -rf ") {
        return format!(
            "Remove-Item -Recurse -Force -LiteralPath '{}' -ErrorAction SilentlyContinue",
            escape_literal(path.trim())
        );
    }

    // `dd if=/dev/zero of=FILE bs=N count=M`
    let dd = Regex::new(r"^dd if=/dev/zero of=(\S+) bs=(\d+) count=(\d+)$")
        .expect("valid dd regex");
    if let Some(caps) = dd.captures(statement) {
        let size: u64 = caps[2].parse().unwrap_or(0) * caps[3].parse().unwrap_or(0);
        return format!(
            "[IO.File]::WriteAllBytes('{}', (New-Object byte[] {size}))",
            escape_literal(caps[1].trim())
        );
    }

    let cp = Regex::new(r"^cp (\S+) (\S+)$").expect("valid cp regex");
    if let Some(caps) = cp.captures(statement) {
        return format!(
            "Copy-Item -LiteralPath '{}' -Destination '{}'",
            escape_literal(caps[1].trim()),
            escape_literal(caps[2].trim())
        );
    }

    if statement == "sleep 0.05" {
        return "Start-Sleep -Milliseconds 50".to_owned();
    }

    // Unknown statements stay verbatim so a missing translation fails loudly.
    statement.to_owned()
}

#[cfg(windows)]
fn escape_literal(value: &str) -> String {
    value.replace('\'', "''")
}

#[cfg(all(test, windows))]
mod tests {
    use super::shell_to_powershell;

    #[test]
    fn translates_gate_wait_and_release() {
        assert_eq!(
            shell_to_powershell(
                r#"while [ ! -f D:/tmp/x/one.gate ]; do sleep 0.05; done; echo released"#
            ),
            "while (-not (Test-Path -LiteralPath 'D:/tmp/x/one.gate')) { Start-Sleep -Milliseconds 50 }; Write-Output 'released'"
        );
    }

    #[test]
    fn translates_embedded_gate_wait() {
        assert_eq!(
            shell_to_powershell(
                r"echo run >> two.log; while [ ! -f D:/tmp/x/two.gate ]; do sleep 0.05; done; echo two > two.txt"
            ),
            "[IO.File]::AppendAllText('two.log', ('run' + [char]10)); while (-not (Test-Path -LiteralPath 'D:/tmp/x/two.gate')) { Start-Sleep -Milliseconds 50 }; [IO.File]::WriteAllText('two.txt', ('two' + [char]10))"
        );
    }

    #[test]
    fn translates_three_stage_checks() {
        assert_eq!(
            shell_to_powershell(r#"test "$(cat one.txt)" = one && echo three > three.txt"#),
            "if ((Get-Content -Raw -LiteralPath 'one.txt').Trim() -ne 'one') { exit 1 }; [IO.File]::WriteAllText('three.txt', ('three' + [char]10))"
        );
    }

    #[test]
    fn translates_flaky_marker_check() {
        assert_eq!(
            shell_to_powershell(
                "if [ ! -f D:/tmp/x/marker ]; then touch D:/tmp/x/marker; exit 1; fi; echo flaky > flaky.txt"
            ),
            "if (-not (Test-Path -LiteralPath 'D:/tmp/x/marker')) { New-Item -ItemType File -Force -Path 'D:/tmp/x/marker' | Out-Null; exit 1 }; [IO.File]::WriteAllText('flaky.txt', ('flaky' + [char]10))"
        );
    }

    #[test]
    fn translates_three_stage_bundle_dot() {
        let dot = r#"digraph Stages {
  one [shape=parallelogram, script="echo one > one.txt"]
  two [shape=parallelogram, script="echo run >> two.log; while [ ! -f D:\\tmp\\x\\two.gate ]; do sleep 0.05; done; echo two > two.txt"]
  three [shape=parallelogram, goal_gate=true, script="test \"$(cat one.txt)\" = one && test \"$(cat two.txt)\" = two && cp two.log three.log"]
}
"#;
        let translated = super::native_dot(dot);
        assert!(translated.contains(r#"language="powershell", script="[IO.File]::WriteAllText('one.txt', ('one' + [char]10))""#));
        assert!(translated.contains(r#"while (-not (Test-Path -LiteralPath 'D:\\tmp\\x\\two.gate'))"#));
        assert!(translated.contains("Copy-Item -LiteralPath 'two.log' -Destination 'three.log'"));
    }

    #[test]
    fn translates_asset_fixture_commands() {
        let translated = shell_to_powershell(
            "mkdir -p assets && dd if=/dev/zero of=assets/medium.bin bs=1048576 count=3 && cp assets/medium.bin assets/same.bin",
        );
        assert!(translated.contains("New-Item -ItemType Directory -Force -Path 'assets'"));
        assert!(translated.contains("[IO.File]::WriteAllBytes('assets/medium.bin', (New-Object byte[] 3145728))"));
        assert!(translated.contains("Copy-Item -LiteralPath 'assets/medium.bin' -Destination 'assets/same.bin'"));
    }
}
