pub(crate) use fabro_test::native_shell::{escape_dot, native_dot};

#[cfg(all(test, windows))]
mod tests {
    use fabro_test::native_shell::shell_to_powershell;

    #[test]
    fn translates_gate_wait_and_release() {
        assert_eq!(
            shell_to_powershell(
                r#"while [ ! -f D:/tmp/x/one.gate ]; do sleep 0.05; done; echo released"#
            ),
            "$announce = $true; while (-not (Test-Path -LiteralPath 'D:/tmp/x/one.gate')) { if ($announce) { [IO.File]::WriteAllText('D:/tmp/x/one.gate.ready', [string]$PID); $announce = $false }; Start-Sleep -Milliseconds 50 }; Write-Output 'released'"
        );
    }

    #[test]
    fn translates_embedded_gate_wait() {
        assert_eq!(
            shell_to_powershell(
                r"echo run >> two.log; while [ ! -f D:/tmp/x/two.gate ]; do sleep 0.05; done; echo two > two.txt"
            ),
            "[IO.File]::AppendAllText('two.log', ('run' + [char]10)); $announce = $true; while (-not (Test-Path -LiteralPath 'D:/tmp/x/two.gate')) { if ($announce) { [IO.File]::WriteAllText('D:/tmp/x/two.gate.ready', [string]$PID); $announce = $false }; Start-Sleep -Milliseconds 50 }; [IO.File]::WriteAllText('two.txt', ('two' + [char]10))"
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
