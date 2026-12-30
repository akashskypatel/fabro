//! Native stand-in for the GitHub CLI. Never fall through to a user's gh.exe.
use std::path::Path;
use std::sync::OnceLock;

static GH: OnceLock<Vec<u8>> = OnceLock::new();

#[expect(
    clippy::disallowed_methods,
    reason = "build a test-only executable in isolated scratch"
)]
pub(super) fn install(dir: &Path, token: Option<&str>) -> std::ffi::OsString {
    let bytes = GH.get_or_init(|| {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("gh.rs");
        let exe = scratch.path().join("gh.exe");
        std::fs::write(&source, r#"
fn main() {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let token = std::env::current_exe().unwrap().with_extension("fixture");
    match args.as_slice() {
        ["auth", "token"] => println!("{}", std::fs::read_to_string(token).unwrap()),
        ["--version"] => println!("gh version 2.89.0"),
        ["auth", "status"] => (),
        ["api", "repos/fabro-sh/fabro/releases/latest", "--jq", ".tag_name"] => println!("v999.0.0"),
        ["release", "view", ..] => println!("v999.0.1-alpha.1"),
        _ => std::process::exit(1),
    }
}
"#).unwrap();
        let status = std::process::Command::new("rustc")
            .arg(&source)
            .arg("-o")
            .arg(&exe)
            .status()
            .expect("compile native GitHub CLI fixture");
        assert!(status.success());
        std::fs::read(exe).unwrap()
    });
    std::fs::write(dir.join("gh.exe"), bytes).unwrap();
    if let Some(value) = token {
        std::fs::write(dir.join("gh.fixture"), value).unwrap();
    }
    // Limit PATH to the fixture, even if the developer has authenticated gh.
    dir.as_os_str().to_owned()
}
