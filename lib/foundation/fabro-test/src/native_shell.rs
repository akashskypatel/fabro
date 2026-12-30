//! Native Windows counterparts to the POSIX shell command stages in the
//! scenario fixtures.
//!
//! On Unix a Petri command stage runs under `bash`; Windows has no bash, and
//! WSL is not a test dependency. The fixtures express short, deterministic
//! shell snippets in their DOT graphs. On Windows we rewrite those snippets to
//! equivalent PowerShell stages (`language="powershell"`) that assert the same
//! file, exit-status, and gate behavior natively.

#[cfg(windows)]
use regex::{Captures, Regex};

/// Escape a value embedded in a DOT double-quoted string attribute.
/// Graphviz DOT consumes `\<char>` as `<char>` for unrecognized escapes, so
/// raw Windows paths would silently lose their separators.
pub fn escape_dot(value: &str) -> String {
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
pub fn native_dot(dot: &str) -> String {
    #[cfg(not(windows))]
    {
        dot.to_owned()
    }
    #[cfg(windows)]
    {
        // Explicitly native fixtures already supply their interpreter.
        if dot.contains("language=\"powershell\"") {
            return dot.to_owned();
        }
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

/// Report the waiting stage's PID once, from inside the polling loop.
/// Callers embedding this script in a graph must escape it for DOT.
#[cfg(windows)]
pub fn powershell_gate_wait(path: &str, poll_ms: u32) -> String {
    let gate = escape_literal(path);
    format!(
        "$announce = $true; while (-not (Test-Path -LiteralPath '{gate}')) {{ \
         if ($announce) {{ [IO.File]::WriteAllText('{gate}.ready', [string]$PID); \
         $announce = $false }}; Start-Sleep -Milliseconds {poll_ms} }}"
    )
}

#[cfg(windows)]
pub fn shell_to_powershell(script: &str) -> String {
    let script = script.trim();
    if let Some(body) = script.strip_prefix("yes ")
        && let Some((line, count)) = body.split_once(" | head -n ")
    {
        let count: usize = count.parse().expect("fixture line count");
        let line = escape_literal(line);
        return format!("[Console]::Write((('{line}' + [char]10) * {count}))");
    }
    if let Some(body) =
        script.strip_prefix("for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do echo ")
        && let Some(word) = body.strip_suffix("; sleep 0.2; done")
    {
        let word = escape_literal(word);
        return format!(
            "1..15 | ForEach-Object {{ Write-Output '{word}'; Start-Sleep -Milliseconds 200 }}"
        );
    }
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
            let placeholder = format!("__FABRO_GATE_WAIT_{}__", placeholders.len());
            placeholders.push(powershell_gate_wait(caps[1].trim(), 50));
            placeholder
        })
        .into_owned();

    // Structured `if [ ! -f MARKER ]; then ...; fi; ...` (flaky stage).
    let if_missing =
        Regex::new(r"if \[ ! -f ([^]]+) \]; then (.*?); fi").expect("valid if-missing regex");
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

    if statement == r"printf '\000\001' > artifacts/data.bin" {
        return "[IO.File]::WriteAllBytes('artifacts/data.bin', [byte[]](0,1))".to_owned();
    }
    if let Some(seconds) = statement.strip_prefix("sleep ")
        && let Ok(seconds) = seconds.parse::<u32>()
    {
        return format!("Start-Sleep -Seconds {seconds}");
    }
    if let Some(text) = statement
        .strip_prefix("echo '")
        .and_then(|s| s.strip_suffix('\''))
    {
        return format!("Write-Output '{}'", escape_literal(text));
    }
    if statement == "git log --format=%s | head -1 | grep -q write" {
        return "if ((git log -1 --format=%s) -notmatch 'write') { exit 1 }".to_owned();
    }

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
        let raw = caps[2].trim();
        let value = if &caps[1] == "printf" && raw.starts_with('\'') && raw.ends_with('\'') {
            raw.trim_matches('\'')
                .split(r"\n")
                .map(escape_literal)
                .collect::<Vec<_>>()
                .join("' + [char]10 + '")
        } else {
            escape_literal(raw)
        };
        let file = escape_literal(caps[4].trim());
        let content = if &caps[1] == "printf" {
            format!("('{value}')")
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
    let dd =
        Regex::new(r"^dd if=/dev/zero of=(\S+) bs=(\d+) count=(\d+)$").expect("valid dd regex");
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
