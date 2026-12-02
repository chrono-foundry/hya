//! Standalone runner for the Native ABI v3 conformance profile.

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    use std::ffi::OsStr;
    use std::path::Path;

    use hya_tool_loader::conformance;

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let result = match args.as_slice() {
        [path] if path == "--help" => {
            println!("Usage: hya-abi-v3-conformance <CDYLIB>");
            return std::process::ExitCode::SUCCESS;
        }
        [worker, path] if worker == OsStr::new("--worker") => {
            return match conformance::run_worker(Path::new(path)) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("{error}");
                    std::process::ExitCode::from(101)
                }
            };
        }
        [path] => conformance::verify(&["--worker"], Path::new(path)),
        _ => Err("usage: hya-abi-v3-conformance <CDYLIB>".into()),
    };
    match result {
        Ok(()) => {
            println!("ABI v3 conformance passed");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("Native ABI v3 conformance requires a Unix host");
    std::process::ExitCode::FAILURE
}
