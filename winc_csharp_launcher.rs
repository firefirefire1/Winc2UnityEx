use std::env;
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let exe = match env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("winc-unity-csharp-lsp: failed to resolve executable path: {e}");
            return ExitCode::from(1);
        }
    };
    let Some(base) = exe.parent() else {
        eprintln!("winc-unity-csharp-lsp: executable has no parent directory");
        return ExitCode::from(1);
    };
    let script = base.join("workspace.py");
    let args: Vec<_> = env::args_os().skip(1).collect();

    let mut last_err = None;
    for py in ["python", "python3", "py"] {
        let mut cmd = Command::new(py);
        if py == "py" {
            cmd.arg("-3");
        }
        cmd.arg(&script)
            .args(&args)
            .env("DOTNET_NOLOGO", "1")
            .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1");
        match cmd.status() {
            Ok(status) => return ExitCode::from(status.code().unwrap_or(1) as u8),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                last_err = Some(e);
                continue;
            }
            Err(e) => {
                eprintln!("winc-unity-csharp-lsp: failed to run {py}: {e}");
                return ExitCode::from(1);
            }
        }
    }
    eprintln!(
        "winc-unity-csharp-lsp: python not found in PATH ({})",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "not found".to_string())
    );
    ExitCode::from(1)
}
